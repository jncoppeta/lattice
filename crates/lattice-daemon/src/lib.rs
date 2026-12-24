use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lattice_core::utc::UtcDateTime;

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}
use lattice_adapters::{
    ActivityTracker, build_interactive_pty_command, discover_catalog_for_profile,
};
use lattice_core::domain::{
    DeliveryStatus, DurableMessage, HarnessProfile, InferenceEndpoint, MessageType, Part,
    resolve_harness_profile,
};
use lattice_core::validate::{SchemaRegistry, parse_yaml_1_2};
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION, sha256_hex};
use lattice_ipc::tls::{
    MtlsDiscovery, build_mtls_server_config, default_tls_dir, load_mtls_discovery,
    load_server_pem_triplet, mtls_env_enabled, pqc_env_required,
    remove_mtls_discovery, write_mtls_discovery,
};
use lattice_ipc::x509::{CertMeta, CertRole, inspect_cert_pem, validate_mtls_bundle};
#[cfg(not(unix))]
use lattice_ipc::{LocalEndpointsDiscovery, write_local_endpoints};
#[cfg(unix)]
use lattice_ipc::verify_same_user_peer;
use lattice_ipc::{
    ERR_BUNDLE_VALIDATION_FAILED, ERR_CONFLICT, ERR_FORBIDDEN_SCOPE, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_NOT_FOUND, ERR_PARSE, ERR_PAYLOAD_TOO_LARGE, ERR_SEAT_TOKEN_REVOKED,
    ERR_UNAUTHENTICATED, ERR_VERSION_IMMUTABLE, MAX_JSONRPC_LINE_BYTES, jsonrpc_err, jsonrpc_ok,
};
#[cfg(unix)]
use lattice_pty::spawn_pty_socket_server;
#[cfg(not(unix))]
use lattice_pty::spawn_pty_tcp_server;
use lattice_pty::{HotReloadSeatState, PtyManager, PtySpawnSpec, spawn_pty_tls_server};
use lattice_runtime::{
    AdapterInvokeRequest, EvalError, EvalLoopStartRequest, EvalRunner, EvaluatorSpec,
    ExecutionEngine, FederationClient, GuardrailDecision, LoopRuntimeContext,
    LoopSupervisorHandle, MultiMachineTraceCollector, MultiMachineTraceQuery, OrchestratorSeat,
    RuntimeError, SeatMailboxHub, collect_multimachine_queue_overview,
    collect_multimachine_resource_overview, invoke_api_adapter, rpc_peer, run_local_evaluation,
    suggest_bundles, validate_watch_path, verify_bundle_mutation_guardrails,
};
use lattice_storage::adapter_store::normalize_adapter_name;
use lattice_storage::loop_store::{
    NATIVE_LOOP_KINDS, WEBHOOK_AUTH_FORMATS, WEBHOOK_AUTH_MODES, normalize_flow_name,
    normalize_loop_name, normalize_webhook_slug,
};
use lattice_storage::queue_store::{
    MAX_QUEUES_PER_SEAT, WorkQueuePullOptions, normalize_queue_name,
};
use lattice_storage::{
    AgentMessageEnqueueInput, AnnotationQueueInput, ApiAdapterUpsertInput, CronScheduleInput,
    EvalDatasetCreateInput, EvalDatasetItemInput, EvalDatasetItemUpdateInput, EvalJobConfigInput,
    EvalJudgeFallbackEntry, EvalTargetInput, EvalTemplateInput, FlowSpec, FlowUpsertInput,
    MESH_POLICY_STORAGE_KEY, MemoryInput, MemoryStore, MeshRbacPolicy, NativeLoopConfig,
    NativeLoopUpsertInput, ScoreConfigInput,
    ScoreFilter, ScoreUpsertInput, SeatScope, Storage, StorageError, VaultSecretWriteInput,
    WebhookUpsertInput, WorkQueueConfig, WorkQueueCreateInput, WorkQueuePushInput,
    canonical_seat_slug, is_internal_eval_judge_span, normalize_decision_mode, seat_id_matches,
};
use serde_json::{Value, json};

pub mod agent_tools;
pub mod cli;
pub mod dag_engine;
pub mod mcp_http;
mod session;
pub mod trace_bridge;
pub mod updater;
pub mod webhook_server;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, watch};
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;
use zeroize::Zeroizing;

pub const EXAMPLE_BUNDLES: &[(&str, &str)] = &[
    (
        "single-agent.bundle.yaml",
        include_str!("../../../documentation/reference/examples/single-agent.bundle.yaml"),
    ),
    (
        "coding.bundle.yaml",
        include_str!("../../../documentation/reference/examples/coding.bundle.yaml"),
    ),
    (
        "parallel-coding.bundle.yaml",
        include_str!("../../../documentation/reference/examples/parallel-coding.bundle.yaml"),
    ),
];

/// Default unprivileged Lattice transport/host port (STUN/TURN 3478 — NEVER privileged port 22).
pub const DEFAULT_TRANSPORT_PORT: u16 = 3478;

/// Mutually-exclusive remote transport mode for `lattice daemon start`.
/// Only ONE remote transport may be active at a time (`Tailcat` default, or `Ssh`),
/// or `TuiOnly` for purely local Unix-socket TUI operation with zero network listeners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonTransport {
    /// Default: unprivileged native Tailcat WireGuard/DERP plane (SSH off, never binds port 22).
    Tailcat,
    /// Opt-in: loopback host API on an unprivileged port for SSH forwarding (Tailcat off, never binds port 22).
    Ssh,
    /// Local TUI-only mode: Unix sockets (`control.sock` + `pty.sock`) only; zero Tailcat/SSH/TCP/UDP listeners.
    TuiOnly,
}

impl DaemonTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tailcat => "tailcat",
            Self::Ssh => "ssh",
            Self::TuiOnly => "tui_only",
        }
    }
}

/// Live transport status reported by `system.info` / `lattice daemon status`.
#[derive(Debug, Clone)]
pub struct TransportStatus {
    pub mode: DaemonTransport,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub tailcat_address: Option<String>,
    pub tailcat_error: Option<String>,
    pub host_api_started: bool,
}

impl Default for TransportStatus {
    fn default() -> Self {
        Self {
            mode: DaemonTransport::TuiOnly,
            port: None,
            bind: None,
            tailcat_address: None,
            tailcat_error: None,
            host_api_started: false,
        }
    }
}

impl TransportStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "tailcat_active": self.mode == DaemonTransport::Tailcat,
            "ssh_active": self.mode == DaemonTransport::Ssh,
            "tui_only": self.mode == DaemonTransport::TuiOnly,
            "port": self.port,
            "bind": self.bind,
            "privileged_port_22": false,
            "tailcat_address": self.tailcat_address,
            "tailcat_error": self.tailcat_error,
            "host_api_started": self.host_api_started,
        })
    }
}

/// Validates a daemon/host/tailcat port selection:
/// - Port 0 is invalid.
/// - Port 22 (SSH) is NEVER auto-started or allowed to be bound by Lattice (privileged port).
/// - Any privileged port `< 1024` is rejected when running without root (`is_root == false`).
pub fn validate_unprivileged_port(port: u16, is_root: bool) -> Result<u16, String> {
    if port == 0 {
        return Err(format!(
            "port 0 is invalid; choose an unprivileged port between 1024 and 65535 (default {DEFAULT_TRANSPORT_PORT})"
        ));
    }
    if port == 22 {
        return Err(format!(
            "port 22 is a privileged SSH port and Lattice will not auto-start or bind it; choose an unprivileged port (>= 1024, default {DEFAULT_TRANSPORT_PORT}) or use the default Tailcat transport"
        ));
    }
    if port < 1024 && !is_root {
        return Err(format!(
            "port {port} is a privileged port (< 1024) and requires root privileges; choose an unprivileged port (>= 1024, default {DEFAULT_TRANSPORT_PORT}) or use the default Tailcat transport"
        ));
    }
    Ok(port)
}

pub fn current_process_is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Resolve mutually-exclusive transport flags for `lattice daemon start`.
/// Defaults to `DaemonTransport::Tailcat`; only ONE transport may be active at a time.
pub fn resolve_transport(
    tailcat: bool,
    ssh: bool,
    no_tailcat: bool,
    tui_only: bool,
) -> Result<DaemonTransport, String> {
    if tailcat && ssh {
        return Err(
            "only one remote transport can be active at a time: pass either --tailcat or --ssh, not both"
                .to_string(),
        );
    }
    if tui_only && (tailcat || ssh) {
        return Err("--tui-only cannot be combined with --tailcat or --ssh".to_string());
    }
    if tailcat && no_tailcat {
        return Err("cannot pass both --tailcat and --no-tailcat".to_string());
    }
    if tui_only {
        Ok(DaemonTransport::TuiOnly)
    } else if ssh {
        Ok(DaemonTransport::Ssh)
    } else if no_tailcat {
        Ok(DaemonTransport::TuiOnly)
    } else {
        Ok(DaemonTransport::Tailcat)
    }
}

/// Optional strict TLS 1.3 mTLS configuration for `RunningDaemon` / `lattice daemon start`.
#[derive(Debug, Clone, Default)]
pub struct DaemonMtlsOptions {
    pub enabled: bool,
    pub required: bool,
    pub allow_fallback: bool,
    pub tls_dir: Option<PathBuf>,
    pub tls_ca: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub tls_vault_ca: Option<String>,
    pub tls_vault_cert: Option<String>,
    pub tls_vault_key: Option<String>,
    pub control_tls_port: u16,
    pub pty_tls_port: u16,
}

/// Live mTLS runtime state & hot-reload channels stored on `DaemonState`.
pub struct DaemonMtlsState {
    pub enabled: bool,
    pub required: bool,
    pub active_unix_sockets: bool,
    pub control_tls_port: Option<u16>,
    pub pty_tls_port: Option<u16>,
    pub tls_dir: PathBuf,
    pub ca_fingerprint_sha256: Option<String>,
    pub server_cert_meta: Option<CertMeta>,
    pub last_reloaded_at: Option<String>,
    pub config: DaemonMtlsOptions,
    pub control_acceptor_tx: Option<watch::Sender<Arc<TlsAcceptor>>>,
    pub pty_acceptor_tx: Option<watch::Sender<Arc<TlsAcceptor>>>,
}

impl Default for DaemonMtlsState {
    fn default() -> Self {
        Self {
            enabled: false,
            required: false,
            active_unix_sockets: true,
            control_tls_port: None,
            pty_tls_port: None,
            tls_dir: default_tls_dir(),
            ca_fingerprint_sha256: None,
            server_cert_meta: None,
            last_reloaded_at: None,
            config: DaemonMtlsOptions::default(),
            control_acceptor_tx: None,
            pty_acceptor_tx: None,
        }
    }
}

impl DaemonMtlsState {
    pub fn to_status_json(&self) -> Value {
        let control_addr = self
            .control_tls_port
            .map(|p| format!("127.0.0.1:{p}"));
        let pty_addr = self.pty_tls_port.map(|p| format!("127.0.0.1:{p}"));
        let server_fp = self
            .server_cert_meta
            .as_ref()
            .map(|m| m.fingerprint_sha256.clone());
        json!({
            "enabled": self.enabled,
            "required": self.required,
            "min_tls_version": "1.3",
            "control_addr": control_addr,
            "pty_addr": pty_addr,
            "control_tls_port": self.control_tls_port,
            "pty_tls_port": self.pty_tls_port,
            "tls_dir": self.tls_dir.display().to_string(),
            "server_cert_meta": self.server_cert_meta,
            "ca_fingerprint_sha256": self.ca_fingerprint_sha256,
            "server_fingerprint_sha256": server_fp,
            "server_name": "localhost",
            "active_unix_sockets": self.active_unix_sockets,
            "last_reloaded_at": self.last_reloaded_at,
            "pqc": {
                "preferred_group": lattice_ipc::tls::PQC_PREFERRED_KX_GROUP,
                "required": lattice_ipc::tls::pqc_env_required(),
                "ciphers": [
                    "TLS_AES_256_GCM_SHA384",
                    "TLS_CHACHA20_POLY1305_SHA256"
                ],
            },
        })
    }

    pub fn to_compact_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "required": self.required,
            "control_addr": self.control_tls_port.map(|p| format!("127.0.0.1:{p}")),
            "pty_addr": self.pty_tls_port.map(|p| format!("127.0.0.1:{p}")),
            "active_unix_sockets": self.active_unix_sockets,
            "ca_fingerprint_sha256": self.ca_fingerprint_sha256,
            "server_fingerprint_sha256": self
                .server_cert_meta
                .as_ref()
                .map(|m| m.fingerprint_sha256.clone()),
            "last_reloaded_at": self.last_reloaded_at,
        })
    }
}

const MAX_DAEMON_PEM_BYTES: u64 = 256 * 1024;

fn validate_tls_bind_port(label: &str, port: u16) -> Result<u16, String> {
    if port == 0 {
        return Ok(0);
    }
    if port == 22 {
        return Err(format!(
            "{label}: port 22 is a privileged SSH port and cannot be used"
        ));
    }
    if port < 1024 {
        return Err(format!(
            "{label}: port {port} is a privileged port (< 1024); choose 0 or >= 1024"
        ));
    }
    Ok(port)
}

fn read_regular_pem_file_capped(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to read symlink: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > MAX_DAEMON_PEM_BYTES {
        return Err(format!(
            "PEM file {} exceeds maximum size ({} > {} bytes)",
            path.display(),
            meta.len(),
            MAX_DAEMON_PEM_BYTES
        ));
    }
    fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
}

fn remove_path_no_symlink(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.file_type().is_dir()
    {
        let _ = fs::remove_file(path);
    }
}

fn resolve_effective_mtls_options(
    store: &Storage,
    opts: &DaemonMtlsOptions,
) -> DaemonMtlsOptions {
    let settings = store.load_settings().unwrap_or_else(|_| json!({}));
    let settings_enabled = settings["mtls_enabled"].as_bool().unwrap_or(false);
    let settings_required_opt = settings.get("mtls_required").and_then(|v| v.as_bool());
    let opt_str = |k: &str| -> Option<String> {
        settings
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };

    let explicit_required = opts.required
        || lattice_ipc::tls::mtls_env_required_explicit_true()
        || settings_required_opt == Some(true);
    let enabled = explicit_required || opts.enabled || mtls_env_enabled() || settings_enabled;
    // Fail-shut by default whenever mTLS is ON; only permit fallback if explicitly opted out.
    let explicit_allow_fallback = opts.allow_fallback
        || lattice_ipc::tls::mtls_env_required_explicit_false()
        || settings_required_opt == Some(false);
    let required = lattice_ipc::tls::resolve_mtls_required_default(
        enabled,
        explicit_required,
        explicit_allow_fallback,
    );
    let tls_dir = opts
        .tls_dir
        .clone()
        .or_else(|| opt_str("mtls_tls_dir").map(PathBuf::from));
    let tls_vault_ca = opts
        .tls_vault_ca
        .clone()
        .or_else(|| opt_str("mtls_vault_ca"));
    let tls_vault_cert = opts
        .tls_vault_cert
        .clone()
        .or_else(|| opt_str("mtls_vault_cert"));
    let tls_vault_key = opts
        .tls_vault_key
        .clone()
        .or_else(|| opt_str("mtls_vault_key"));

    DaemonMtlsOptions {
        enabled,
        required,
        allow_fallback: enabled && !required,
        tls_dir,
        tls_ca: opts.tls_ca.clone(),
        tls_cert: opts.tls_cert.clone(),
        tls_key: opts.tls_key.clone(),
        tls_vault_ca,
        tls_vault_cert,
        tls_vault_key,
        control_tls_port: opts.control_tls_port,
        pty_tls_port: opts.pty_tls_port,
    }
}

fn load_daemon_mtls_acceptor(
    store: &Storage,
    cfg: &DaemonMtlsOptions,
) -> Result<(Arc<TlsAcceptor>, CertMeta, CertMeta, PathBuf), String> {
    let effective_dir = cfg.tls_dir.clone().unwrap_or_else(default_tls_dir);

    let has_custom_source = cfg.tls_ca.is_some()
        || cfg.tls_cert.is_some()
        || cfg.tls_key.is_some()
        || cfg.tls_vault_ca.is_some()
        || cfg.tls_vault_cert.is_some()
        || cfg.tls_vault_key.is_some();

    let (ca_pem, cert_pem, key_pem): (Vec<u8>, Vec<u8>, Zeroizing<Vec<u8>>) =
        if !has_custom_source {
            load_server_pem_triplet(Some(&effective_dir), "daemon")?
        } else {
            let env_path = |name: &str| -> Option<PathBuf> {
                std::env::var(name)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            };
            let ca = if let Some(ref sec) = cfg.tls_vault_ca {
                store
                    .vault_decrypt_internal_only(sec)
                    .map_err(|e| format!("failed to load CA from Vault secret '{sec}': {e}"))?
                    .to_vec()
            } else {
                let p = cfg
                    .tls_ca
                    .clone()
                    .or_else(|| env_path("LATTICE_TLS_CA"))
                    .unwrap_or_else(|| effective_dir.join("ca.crt"));
                read_regular_pem_file_capped(&p)?
            };

            let cert = if let Some(ref sec) = cfg.tls_vault_cert {
                store
                    .vault_decrypt_internal_only(sec)
                    .map_err(|e| format!("failed to load server cert from Vault secret '{sec}': {e}"))?
                    .to_vec()
            } else {
                let p = cfg
                    .tls_cert
                    .clone()
                    .or_else(|| env_path("LATTICE_TLS_CERT"))
                    .unwrap_or_else(|| effective_dir.join("daemon.crt"));
                read_regular_pem_file_capped(&p)?
            };

            let key = if let Some(ref sec) = cfg.tls_vault_key {
                store
                    .vault_decrypt_internal_only(sec)
                    .map_err(|e| format!("failed to load server key from Vault secret '{sec}': {e}"))?
            } else {
                let p = cfg
                    .tls_key
                    .clone()
                    .or_else(|| env_path("LATTICE_TLS_KEY"))
                    .unwrap_or_else(|| effective_dir.join("daemon.key"));
                Zeroizing::new(read_regular_pem_file_capped(&p)?)
            };
            (ca, cert, key)
        };

    let ca_str = std::str::from_utf8(&ca_pem)
        .map_err(|_| "CA PEM is not valid UTF-8".to_string())?;
    let cert_str = std::str::from_utf8(&cert_pem)
        .map_err(|_| "server certificate PEM is not valid UTF-8".to_string())?;
    let key_str = Zeroizing::new(
        String::from_utf8(key_pem.to_vec())
            .map_err(|_| "server private key PEM is not valid UTF-8".to_string())?,
    );

    let ca_meta = inspect_cert_pem(ca_str)?;
    let server_meta = validate_mtls_bundle(ca_str, cert_str, &key_str, CertRole::Server)?;
    let server_cfg = build_mtls_server_config(&ca_pem, &cert_pem, &key_pem)?;
    Ok((
        Arc::new(TlsAcceptor::from(server_cfg)),
        ca_meta,
        server_meta,
        effective_dir,
    ))
}

fn build_mtls_discovery_manifest(
    runtime_dir: &Path,
    required: bool,
    control_tls_port: u16,
    pty_tls_port: u16,
    ca_fingerprint_sha256: &str,
    server_meta: &CertMeta,
) -> MtlsDiscovery {
    let existing_web_port = load_mtls_discovery(runtime_dir).and_then(|d| d.web_mtls_port);
    MtlsDiscovery {
        version: 1,
        enabled: true,
        required,
        pqc_required: pqc_env_required(),
        min_tls_version: "1.3".to_string(),
        bind: "127.0.0.1".to_string(),
        control_tls_port,
        pty_tls_port,
        web_mtls_port: existing_web_port,
        unix_sockets_enabled: !required,
        ca_fingerprint_sha256: ca_fingerprint_sha256.to_string(),
        daemon_cert_fingerprint_sha256: server_meta.fingerprint_sha256.clone(),
        daemon_cert_not_after: server_meta.not_after_rfc3339.clone(),
        pid: std::process::id(),
        updated_at: now_rfc3339(),
    }
}

#[derive(Debug, Clone)]
pub struct VirtualAgentRecord {
    pub seat_id: String,
    pub name: String,
    pub mcp_session_id: String,
    pub workspace_id: String,
    pub last_seen_ms: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct HotReloadManifest {
    control_token: String,
    seats: Vec<HotReloadSeatState>,
}

fn load_and_unlink_hot_reload_manifest() -> Option<HotReloadManifest> {
    let path_str = std::env::var("LATTICE_HOT_RELOAD_MANIFEST").ok()?;
    if path_str.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(&path_str);
    // Clear env var so child processes spawned by this daemon never see it
    // SAFETY: called during single-threaded startup before spawning child processes.
    unsafe { std::env::remove_var("LATTICE_HOT_RELOAD_MANIFEST") };
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_str(&raw).ok()
}

#[derive(Clone)]
pub struct DaemonState {
    pub control_token: String,
    pub store: Arc<Mutex<Storage>>,
    pub schemas: Arc<SchemaRegistry>,
    pub pty: PtyManager,
    pub activity: ActivityTracker,
    pub engine: ExecutionEngine,
    pub orchestrator: OrchestratorSeat,
    pub runtime_dir: PathBuf,
    pub started_at: String,
    pub transport: Arc<Mutex<TransportStatus>>,
    pub trace_bridge: Arc<trace_bridge::TraceBridgeRuntime>,
    pub updater: Arc<updater::UpdaterRuntime>,
    pub eval_runner: EvalRunner,
    pub queue_notify: Arc<tokio::sync::Notify>,
    pub mailbox_hub: SeatMailboxHub,
    pub federation: FederationClient,
    pub loop_supervisor: LoopSupervisorHandle,
    pub webhook_runtime: Arc<Mutex<Option<Arc<webhook_server::WebhookRuntime>>>>,
    pub mtls_state: Arc<RwLock<DaemonMtlsState>>,
    pub data_dir: PathBuf,
    pub local_machine_id: String,
    pub pending_msg_counts: Arc<std::sync::RwLock<HashMap<String, usize>>>,
    pub concurrent_store: Storage,
    pub virtual_agents: Arc<std::sync::RwLock<HashMap<String, VirtualAgentRecord>>>,
    pub mcp_session_seats: Arc<std::sync::RwLock<HashMap<String, String>>>,
    pub hot_reload_notify: Arc<tokio::sync::Notify>,
    pub hot_reload_target: Arc<Mutex<Option<PathBuf>>>,
}

enum ClientRole {
    Unauthenticated,
    Control,
    Adapter { seat_id: String, instance_id: String },
}

pub const HOTWASH_BUNDLE_YAML: &str =
    include_str!("../../../bundles/hotwash-postmortem.bundle.yaml");

pub struct RunningDaemon {
    pub state: DaemonState,
    shutdown_tx: watch::Sender<bool>,
    control_task: Option<tokio::task::JoinHandle<()>>,
    pty_task: Option<tokio::task::JoinHandle<()>>,
    control_tls_task: Option<tokio::task::JoinHandle<()>>,
    pty_tls_task: Option<tokio::task::JoinHandle<()>>,
    webhook_task: Option<tokio::task::JoinHandle<()>>,
    mcp_http_task: Option<tokio::task::JoinHandle<()>>,
    cron_task: tokio::task::JoinHandle<()>,
    otlp_task: tokio::task::JoinHandle<()>,
    /// Exclusive OS-level `flock` on `runtime_dir/daemon.lock` held for the daemon's lifetime.
    /// Prevents a second daemon from silently hijacking `control.sock` / `control.token` while
    /// releasing automatically even on `SIGKILL`.
    _runtime_lock: Option<fs::File>,
}

struct PendingWebhookBind {
    preferred_port: Option<u16>,
    bind_host: Option<String>,
    shutdown_rx: watch::Receiver<bool>,
    strict_port_error: bool,
}

/// Acquires an exclusive non-blocking OS lock (`flock`) on `runtime_dir/daemon.lock`.
/// Prevents duplicate daemons from silently unlinking `control.sock` or overwriting `control.token`
/// while releasing automatically on process exit (even `SIGKILL`).
fn acquire_runtime_dir_lock(
    runtime_dir: &Path,
) -> Result<Option<fs::File>, Box<dyn std::error::Error>> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let lock_path = runtime_dir.join("daemon.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let existing_pid = fs::read_to_string(runtime_dir.join("daemon.pid"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            return Err(format!(
                "another lattice daemon (pid {existing_pid}) is already running in {} ({err}) — stop it first with 'lattice stop'",
                runtime_dir.display()
            )
            .into());
        }
        Ok(Some(file))
    }
    #[cfg(not(unix))]
    {
        let _ = runtime_dir;
        Ok(None)
    }
}

impl RunningDaemon {
    pub fn start(data_dir: &Path, runtime_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let (mut daemon, pending_wh) = Self::start_core(
            data_dir,
            runtime_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )?;
        if let Some(wh) = pending_wh {
            let store = daemon.state.store.clone();
            let qn = daemon.state.queue_notify.clone();
            let fed = daemon.state.federation.clone();
            let slot = daemon.state.webhook_runtime.clone();
            let wh_handle = tokio::spawn(async move {
                if let Ok((rt, inner_handle)) = webhook_server::spawn_webhook_ingest_server(
                    store,
                    qn,
                    fed,
                    wh.preferred_port,
                    wh.bind_host,
                    wh.shutdown_rx,
                )
                .await
                {
                    *slot.lock().unwrap() = Some(rt);
                    let _ = inner_handle.await;
                }
            });
            daemon.webhook_task = Some(wh_handle);
        }
        Ok(daemon)
    }

    pub async fn start_with_options(
        data_dir: &Path,
        runtime_dir: &Path,
        mtls_opts: DaemonMtlsOptions,
        webhook_port: Option<u16>,
        disable_webhooks: bool,
        tui_only: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (mut daemon, pending_wh) = Self::start_core(
            data_dir,
            runtime_dir,
            mtls_opts,
            webhook_port,
            disable_webhooks,
            tui_only,
        )?;
        if let Some(wh) = pending_wh {
            match webhook_server::spawn_webhook_ingest_server(
                daemon.state.store.clone(),
                daemon.state.queue_notify.clone(),
                daemon.state.federation.clone(),
                wh.preferred_port,
                wh.bind_host,
                wh.shutdown_rx,
            )
            .await
            {
                Ok((rt, handle)) => {
                    *daemon.state.webhook_runtime.lock().unwrap() = Some(rt);
                    daemon.webhook_task = Some(handle);
                }
                Err(e) => {
                    if wh.strict_port_error {
                        let _ = daemon.shutdown_tx.send(true);
                        return Err(e.into());
                    }
                    eprintln!("warning: webhook HTTP receiver unavailable: {e}");
                }
            }
        }
        Ok(daemon)
    }

    fn start_core(
        data_dir: &Path,
        runtime_dir: &Path,
        raw_mtls_opts: DaemonMtlsOptions,
        webhook_port: Option<u16>,
        disable_webhooks: bool,
        tui_only: bool,
    ) -> Result<(Self, Option<PendingWebhookBind>), Box<dyn std::error::Error>> {
        lattice_core::platform::ensure_private_dir(runtime_dir)?;

        // Acquire an exclusive non-blocking OS lock on `runtime_dir/daemon.lock` BEFORE touching
        // storage, `control.token`, `daemon.pid`, or `control.sock` so a second daemon instance
        // can never silently hijack or corrupt a live daemon's runtime directory.
        let runtime_lock = acquire_runtime_dir_lock(runtime_dir)?;

        let store = Storage::open(data_dir)?;
        let _unacked = store.recover_unacked_outbox_count()?;
        let local_machine_id = store.local_machine_id();
        let persisted_settings = store.load_settings().unwrap_or_else(|_| json!({}));
        let effective_mtls = resolve_effective_mtls_options(&store, &raw_mtls_opts);

        if effective_mtls.enabled {
            validate_tls_bind_port("control_tls_port", effective_mtls.control_tls_port)?;
            validate_tls_bind_port("pty_tls_port", effective_mtls.pty_tls_port)?;
        }

        // Load & validate mTLS bundle up front (fail-closed if mTLS enabled/required!)
        let loaded_mtls = if effective_mtls.enabled {
            Some(load_daemon_mtls_acceptor(&store, &effective_mtls)?)
        } else {
            remove_mtls_discovery(runtime_dir);
            None
        };

        let hot_reload_manifest = load_and_unlink_hot_reload_manifest();
        let control_token = if let Some(ref m) = hot_reload_manifest
            && !m.control_token.trim().is_empty()
        {
            m.control_token.clone()
        } else {
            let token_seed = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            sha256_hex(token_seed.as_bytes())
        };

        let token_path = runtime_dir.join("control.token");
        lattice_core::platform::write_private_atomic(
            &token_path,
            format!("{control_token}\n").as_bytes(),
        )?;

        let pid_path = runtime_dir.join("daemon.pid");
        lattice_core::platform::write_private_atomic(
            &pid_path,
            format!("{}\n", std::process::id()).as_bytes(),
        )?;

        let sock_path = runtime_dir.join("control.sock");
        #[cfg(unix)]
        let pty_sock_path = runtime_dir.join("pty.sock");
        #[cfg(unix)]
        let unix_listener = if effective_mtls.required {
            // Strict mTLS-only mode: remove any stale Unix sockets and do NOT bind them.
            remove_path_no_symlink(&sock_path);
            remove_path_no_symlink(&pty_sock_path);
            None
        } else {
            remove_path_no_symlink(&sock_path);
            lattice_ipc::validate_unix_socket_path(&sock_path)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let l = UnixListener::bind(&sock_path)?;
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
            Some(l)
        };
        #[cfg(not(unix))]
        let local_tcp_listener = if effective_mtls.required {
            remove_path_no_symlink(&runtime_dir.join("endpoints.json"));
            None
        } else {
            let std_l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            std_l.set_nonblocking(true)?;
            let port = std_l.local_addr()?.port();
            Some((TcpListener::from_std(std_l)?, port))
        };

        let store_arc = Arc::new(Mutex::new(store));
        let schemas = Arc::new(SchemaRegistry::new());
        let pty = PtyManager::new();
        if let Some(manifest) = hot_reload_manifest {
            let adopted = pty.adopt_hot_reload_seats(manifest.seats);
            if adopted > 0 {
                eprintln!(
                    "lattice daemon hot-reload: seamlessly adopted {adopted} live PTY pane(s) (pid={})",
                    std::process::id()
                );
            }
        }
        let activity = ActivityTracker::new();
        let engine = ExecutionEngine::with_activity(
            store_arc.clone(),
            schemas.clone(),
            pty.clone(),
            activity.clone(),
        )
        .with_runtime_dir(runtime_dir.to_path_buf());
        let default_orch_harness = std::env::var("LATTICE_ORCHESTRATOR_HARNESS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(lattice_adapters::default_installed_orchestrator_harness);
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let orchestrator = OrchestratorSeat::new(
            default_orch_harness,
            store_arc.clone(),
            pty.clone(),
            activity.clone(),
            runtime_dir.to_path_buf(),
            cwd.clone(),
        );
        let eval_runner = EvalRunner::new(store_arc.clone(), cwd);
        let queue_notify = Arc::new(tokio::sync::Notify::new());
        let mailbox_hub = SeatMailboxHub::new(Some(runtime_dir.to_path_buf()));
        let federation = FederationClient::new(store_arc.clone());
        let loop_supervisor = LoopSupervisorHandle::spawn(LoopRuntimeContext {
            store: store_arc.clone(),
            pty: pty.clone(),
            engine: Some(engine.clone()),
            queue_notify: queue_notify.clone(),
            mailbox_hub: mailbox_hub.clone(),
            federation: federation.clone(),
            data_dir: data_dir.to_path_buf(),
            machine_id: local_machine_id,
        });

        let trace_bridge = trace_bridge::TraceBridgeRuntime::new();
        trace_bridge.set_eval_runner(eval_runner.clone());
        let updater = updater::UpdaterRuntime::new();
        let mtls_state = Arc::new(RwLock::new(DaemonMtlsState {
            enabled: effective_mtls.enabled,
            required: effective_mtls.required,
            active_unix_sockets: !effective_mtls.required,
            tls_dir: effective_mtls.tls_dir.clone().unwrap_or_else(default_tls_dir),
            config: effective_mtls.clone(),
            ..DaemonMtlsState::default()
        }));

        let (data_dir_cached, local_machine_id_cached, pending_msg_counts_cached, concurrent_store) = {
            let st = store_arc.lock().unwrap();
            (
                st.data_dir().to_path_buf(),
                st.local_machine_id(),
                st.pending_agent_msg_counts_handle(),
                st.concurrent_handle(),
            )
        };
        let state = DaemonState {
            control_token: control_token.clone(),
            store: store_arc.clone(),
            schemas,
            pty: pty.clone(),
            activity,
            engine,
            orchestrator,
            runtime_dir: runtime_dir.to_path_buf(),
            started_at: now_rfc3339(),
            transport: Arc::new(Mutex::new(TransportStatus::default())),
            trace_bridge: trace_bridge.clone(),
            updater,
            eval_runner,
            queue_notify,
            mailbox_hub,
            federation,
            loop_supervisor,
            webhook_runtime: Arc::new(Mutex::new(None)),
            mtls_state: mtls_state.clone(),
            data_dir: data_dir_cached,
            local_machine_id: local_machine_id_cached,
            pending_msg_counts: pending_msg_counts_cached,
            concurrent_store,
            virtual_agents: Arc::new(std::sync::RwLock::new(HashMap::new())),
            mcp_session_seats: Arc::new(std::sync::RwLock::new(HashMap::new())),
            hot_reload_notify: Arc::new(tokio::sync::Notify::new()),
            hot_reload_target: Arc::new(Mutex::new(None)),
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        #[cfg(unix)]
        let pty_task = if effective_mtls.required {
            None
        } else {
            Some(spawn_pty_socket_server(
                runtime_dir,
                control_token.clone(),
                pty.clone(),
                shutdown_rx.clone(),
            )?)
        };
        #[cfg(not(unix))]
        let pty_task = if let Some((_, ctrl_port)) = local_tcp_listener.as_ref() {
            let (pty_port, handle) = spawn_pty_tcp_server(
                control_token.clone(),
                pty.clone(),
                shutdown_rx.clone(),
            )?;
            write_local_endpoints(
                runtime_dir,
                &LocalEndpointsDiscovery {
                    control_port: *ctrl_port,
                    pty_port,
                    bus_port: 0,
                    web_port: 0,
                    pid: std::process::id(),
                },
            )?;
            Some(handle)
        } else {
            None
        };

        let mut control_tls_task = None;
        let mut pty_tls_task = None;
        if let Some((acceptor, ca_meta, server_meta, eff_tls_dir)) = loaded_mtls {
            let std_ctrl_listener =
                std::net::TcpListener::bind(("127.0.0.1", effective_mtls.control_tls_port))?;
            std_ctrl_listener.set_nonblocking(true)?;
            let actual_ctrl_port = std_ctrl_listener.local_addr()?.port();
            let ctrl_tls_listener = TcpListener::from_std(std_ctrl_listener)?;

            let (ctrl_acc_tx, ctrl_acc_rx) = watch::channel(acceptor.clone());
            let (pty_acc_tx, pty_acc_rx) = watch::channel(acceptor);

            let (actual_pty_port, pty_tls_handle) = spawn_pty_tls_server(
                effective_mtls.pty_tls_port,
                pty_acc_rx,
                control_token.clone(),
                pty.clone(),
                shutdown_rx.clone(),
            )?;

            let discovery = build_mtls_discovery_manifest(
                runtime_dir,
                effective_mtls.required,
                actual_ctrl_port,
                actual_pty_port,
                &ca_meta.fingerprint_sha256,
                &server_meta,
            );
            write_mtls_discovery(runtime_dir, &discovery)?;

            {
                let mut ms = mtls_state.try_write().expect("newly created mtls_state");
                ms.enabled = true;
                ms.required = effective_mtls.required;
                ms.active_unix_sockets = !effective_mtls.required;
                ms.control_tls_port = Some(actual_ctrl_port);
                ms.pty_tls_port = Some(actual_pty_port);
                ms.tls_dir = eff_tls_dir;
                ms.ca_fingerprint_sha256 = Some(ca_meta.fingerprint_sha256);
                ms.server_cert_meta = Some(server_meta);
                ms.last_reloaded_at = Some(now_rfc3339());
                ms.control_acceptor_tx = Some(ctrl_acc_tx);
                ms.pty_acceptor_tx = Some(pty_acc_tx);
            }

            let tls_loop_state = state.clone();
            let mut tls_shutdown_rx = shutdown_rx.clone();
            let tls_conn_sem = Arc::new(tokio::sync::Semaphore::new(1024));
            let tls_rt_cleanup = runtime_dir.to_path_buf();
            let tls_pid_cleanup = pid_path.clone();
            let remove_pid_here = effective_mtls.required;
            #[cfg(unix)]
            let my_uid = unsafe { libc::geteuid() };
            #[cfg(not(unix))]
            let my_uid = 0u32;

            control_tls_task = Some(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tls_shutdown_rx.changed() => {
                            if *tls_shutdown_rx.borrow() {
                                break;
                            }
                        }
                        accepted = ctrl_tls_listener.accept() => {
                            if let Ok((tcp, peer_addr)) = accepted {
                                let is_loopback = peer_addr.ip().is_loopback();
                                let _ = tcp.set_nodelay(true);
                                let Ok(permit) = tls_conn_sem.clone().try_acquire_owned() else {
                                    drop(tcp);
                                    continue;
                                };
                                let acc = ctrl_acc_rx.borrow().clone();
                                let st = tls_loop_state.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let tls_stream = match tokio::time::timeout(
                                        Duration::from_secs(5),
                                        acc.accept(tcp),
                                    )
                                    .await
                                    {
                                        Ok(Ok(s)) => s,
                                        _ => return,
                                    };
                                    let peer_der = tls_stream
                                        .get_ref()
                                        .1
                                        .peer_certificates()
                                        .and_then(|certs| certs.first())
                                        .map(|c| c.as_ref());
                                    let provenance = classify_mtls_provenance(is_loopback, peer_der);
                                    handle_control_client_io(tls_stream, my_uid, provenance, st)
                                        .await;
                                });
                            }
                        }
                    }
                }
                remove_mtls_discovery(&tls_rt_cleanup);
                if remove_pid_here {
                    let _ = fs::remove_file(tls_pid_cleanup);
                }
            }));
            pty_tls_task = Some(pty_tls_handle);
        }

        let otlp_task = trace_bridge::spawn_otlp_ingest_server(
            store_arc,
            trace_bridge,
            pty,
            shutdown_rx.clone(),
        );

        let loop_state = state.clone();
        let cron_state = state.clone();
        let mut cron_shutdown_rx = shutdown_rx.clone();
        let sock_cleanup = sock_path.clone();
        let pid_cleanup = pid_path.clone();

        // Run fast non-blocking startup maintenance: hot/cold memory tiers, aggressive 7d trace roll-off,
        // and mark any previously in-flight eval runs as "interrupted" for crash-resumable `eval.run.resume`.
        {
            if let Ok(mut st) = cron_state.store.lock() {
                let _ = st.maintain_memory_tiers(None, None, 500);
                let _ = st.prune_old_traces(None, None);
                let _ = st.mark_interrupted_eval_runs();
                let _ = st.reconcile_orphaned_runs_on_startup();
                let _ = st.reclaim_all_work_queue_leases();
            }
        }

        // Optional, configurable Cron Scheduler + periodic Hot/Cold Memory maintenance loop:
        // Cron scheduling is dormant when `cron_scheduler_enabled == false` (default),
        // while lightweight hot->cold demotion & cold roll-off runs hourly in bounded batches.
        let cron_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick_count: u64 = 0;
            loop {
                tokio::select! {
                    _ = cron_shutdown_rx.changed() => {
                        if *cron_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        tick_count = tick_count.wrapping_add(1);
                        // Reclaim expired work-queue leases so crashed workers never strand jobs
                        if let Ok(mut st) = cron_state.store.lock()
                            && let Ok(reclaimed) = st.reclaim_all_work_queue_leases()
                            && reclaimed > 0
                        {
                            cron_state.queue_notify.notify_waiters();
                        }
                        if tick_count.is_multiple_of(120) {
                            let mut st = cron_state.store.lock().unwrap();
                            let _ = st.maintain_memory_tiers(None, None, 500);
                            let _ = st.prune_old_traces(None, None);
                            let _ = st.compact_and_checkpoint();
                        }
                        let (enabled, hotwash_active) = {
                            let st = cron_state.store.lock().unwrap();
                            (st.cron_scheduler_enabled(), st.hotwash_active())
                        };
                        if !enabled {
                            continue;
                        }
                        let now = UtcDateTime::now();
                        let due = {
                            cron_state
                                .store
                                .lock()
                                .unwrap()
                                .list_due_schedules(now)
                                .unwrap_or_default()
                        };
                        for sch in due {
                            // Cleanly skip Hotwash schedules when Hotwash is disabled or no harness is configured.
                            if sch.bundle_id == "lattice.hotwash"
                                && !hotwash_active
                                && sch.harness_override.as_deref().map(str::trim).unwrap_or("").is_empty()
                            {
                                continue;
                            }
                            // Prevent overlapping concurrent runs of the same schedule
                            if let Some(ref last_rid) = sch.last_run_id {
                                let still_running = cron_state
                                    .store
                                    .lock()
                                    .unwrap()
                                    .get_run_summary(last_rid)
                                    .ok()
                                    .and_then(|r| {
                                        r.get("status")
                                            .and_then(|v| v.as_str())
                                            .map(|s| s == "running")
                                    })
                                    .unwrap_or(false);
                                if still_running {
                                    let _ = cron_state
                                        .store
                                        .lock()
                                        .unwrap()
                                        .advance_schedule_next_run(&sch.schedule_id, now);
                                    continue;
                                }
                            }
                            let _ = ensure_hotwash_registered_if_needed(&cron_state, &sch.bundle_id);
                            let started = {
                                cron_state.store.lock().unwrap().start_bundle_run(
                                    &sch.bundle_id,
                                    sch.bundle_version.as_deref(),
                                    &sch.inputs,
                                    None,
                                    None,
                                )
                            };
                            if let Ok((run_id, _ver)) = started {
                                let _ = cron_state
                                    .store
                                    .lock()
                                    .unwrap()
                                    .mark_schedule_triggered(&sch.schedule_id, &run_id, now);
                                let eng = cron_state.engine.clone();
                                let rid = run_id.clone();
                                let h_ov = sch.harness_override.clone();
                                tokio::spawn(async move {
                                    let _ = eng.execute_run(&rid, h_ov).await;
                                });
                            } else {
                                // Advance next_run_at so failing schedules do not hot-loop every 30s.
                                let _ = cron_state
                                    .store
                                    .lock()
                                    .unwrap()
                                    .advance_schedule_next_run(&sch.schedule_id, now);
                            }
                        }
                    }
                }
            }
        });

        // Event-driven + periodic Seat Reaper: immediately marks shut-down/expired seats closed
        // on `event.seat.shutdown`, reaps exited PTYs, and kills any lingering `run_*` seat PTY
        // whose run or seat has reached a terminal state (zero leftover background seat processes!).
        let reaper_state = state.clone();
        let mut reaper_shutdown_rx = shutdown_rx.clone();
        let _reaper_task = tokio::spawn(async move {
            let mut engine_events = reaper_state.engine.subscribe_events();
            let mut reap_interval = tokio::time::interval(std::time::Duration::from_secs(3));
            reap_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = reaper_shutdown_rx.changed() => {
                        if *reaper_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    ev = engine_events.recv() => {
                        if let Ok(v) = ev {
                            match v.get("method").and_then(|m| m.as_str()) {
                                Some("event.seat.shutdown") => {
                                    if let Some(sid) = v.pointer("/params/seat_id").and_then(|s| s.as_str()) {
                                        reaper_state.mailbox_hub.mark_seat_closed(sid);
                                    }
                                }
                                Some("event.run.status_changed") => {
                                    let status = v.pointer("/params/status").and_then(|s| s.as_str()).unwrap_or("");
                                    if matches!(status, "completed" | "failed" | "cancelled")
                                        && let Some(rid) = v.pointer("/params/run_id").and_then(|s| s.as_str())
                                    {
                                        let prefix = format!("{rid}:");
                                        for sid in reaper_state.pty.live_seat_ids() {
                                            if sid.starts_with(&prefix) {
                                                reaper_state.pty.kill(&sid);
                                                reaper_state.mailbox_hub.mark_seat_closed(&sid);
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ = reap_interval.tick() => {
                        let _ = reaper_state.pty.reap_dead_seats();
                        // Verify no live `run_*` / `ctrl_*` seat PTY lingers after its seat or run finished
                        let live_run_ptys: Vec<String> = reaper_state
                            .pty
                            .real_pty_seat_ids()
                            .into_iter()
                            .filter(|sid| {
                                (sid.starts_with("run_") || sid.starts_with("ctrl_"))
                                    && !reaper_state.engine.is_seat_active(sid)
                            })
                            .collect();
                        if !live_run_ptys.is_empty() {
                            let stale_sids: Vec<String> = {
                                let st = reaper_state.store.lock().unwrap();
                                live_run_ptys
                                    .into_iter()
                                    .filter(|sid| {
                                        let rid = sid.split_once(':').map(|(r, _)| r).unwrap_or("");
                                        let run_terminal = st
                                            .get_run_summary(rid)
                                            .map(|r| {
                                                matches!(
                                                    r["status"].as_str().unwrap_or(""),
                                                    "completed" | "failed" | "cancelled"
                                                )
                                            })
                                            .unwrap_or(true);
                                        if run_terminal {
                                            return true;
                                        }
                                        st.get_seat(sid)
                                            .map(|s| {
                                                matches!(
                                                    s["status"].as_str().unwrap_or(""),
                                                    "completed" | "failed" | "cancelled" | "crashed" | "exited" | "shutdown"
                                                )
                                            })
                                            .unwrap_or(true)
                                    })
                                    .collect()
                            };
                            for sid in stale_sids {
                                reaper_state.pty.kill(&sid);
                                reaper_state.activity.clear_seat(&sid);
                                reaper_state.mailbox_hub.mark_seat_closed(&sid);
                            }
                        }
                    }
                }
            }
        });

        let mut cap_shutdown = shutdown_rx.clone();
        #[cfg(unix)]
        let control_task = if let Some(listener) = unix_listener {
            let mut unix_shutdown_rx = shutdown_rx.clone();
            let control_conn_sem = Arc::new(tokio::sync::Semaphore::new(1024));
            Some(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = unix_shutdown_rx.changed() => {
                            if *unix_shutdown_rx.borrow() {
                                break;
                            }
                        }
                        accepted = listener.accept() => {
                            if let Ok((stream, _)) = accepted {
                                let Ok(permit) = control_conn_sem.clone().try_acquire_owned() else {
                                    drop(stream);
                                    continue;
                                };
                                let st = loop_state.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_connection(stream, st).await;
                                });
                            }
                        }
                    }
                }
                let _ = fs::remove_file(sock_cleanup);
                let _ = fs::remove_file(pid_cleanup);
            }))
        } else {
            None
        };
        #[cfg(not(unix))]
        let control_task = if let Some((listener, _)) = local_tcp_listener {
            let mut tcp_shutdown_rx = shutdown_rx.clone();
            let control_conn_sem = Arc::new(tokio::sync::Semaphore::new(1024));
            let ep_cleanup = runtime_dir.join("endpoints.json");
            let _ = sock_cleanup;
            Some(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tcp_shutdown_rx.changed() => {
                            if *tcp_shutdown_rx.borrow() {
                                break;
                            }
                        }
                        accepted = listener.accept() => {
                            if let Ok((stream, _)) = accepted {
                                let _ = stream.set_nodelay(true);
                                let Ok(permit) = control_conn_sem.clone().try_acquire_owned() else {
                                    drop(stream);
                                    continue;
                                };
                                let st = loop_state.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_control_client_io(
                                        stream,
                                        0,
                                        TransportProvenance::LoopbackToken,
                                        st,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                }
                let _ = fs::remove_file(ep_cleanup);
                let _ = fs::remove_file(pid_cleanup);
            }))
        } else {
            None
        };

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        session::restore(data_dir, runtime_dir, &state.pty, &cwd);
        let cap_pty = state.pty.clone();
        let cap_data = data_dir.to_path_buf();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cap_shutdown.changed() => {
                        if *cap_shutdown.borrow() {
                            let d = cap_data.clone();
                            let p = cap_pty.clone();
                            let _ = tokio::task::spawn_blocking(move || session::capture(&d, &p)).await;
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        let d = cap_data.clone();
                        let p = cap_pty.clone();
                        let _ = tokio::task::spawn_blocking(move || session::capture(&d, &p)).await;
                    }
                }
            }
        });

        let settings_wh_enabled = persisted_settings["webhook_ingest_enabled"]
            .as_bool()
            .unwrap_or(true);
        let settings_wh_port = persisted_settings["webhook_ingest_port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok());
        let settings_wh_bind = persisted_settings["webhook_ingest_bind"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let effective_wh_enabled = !disable_webhooks
            && settings_wh_enabled
            && (!tui_only || webhook_port.is_some());
        let pending_wh = if effective_wh_enabled {
            Some(PendingWebhookBind {
                preferred_port: webhook_port.or(settings_wh_port),
                bind_host: settings_wh_bind,
                shutdown_rx: shutdown_rx.clone(),
                strict_port_error: webhook_port.is_some(),
            })
        } else {
            None
        };

        dag_engine::warm_cache(&state.data_dir);

        let mcp_http_task = match mcp_http::spawn_always_on_mcp_http(
            state.clone(),
            runtime_dir,
            control_token.clone(),
            shutdown_rx.clone(),
        ) {
            Ok(h) => Some(h.task),
            Err(e) => {
                eprintln!("warning: always-on MCP HTTP server unavailable: {e}");
                None
            }
        };

        Ok((
            Self {
                state,
                shutdown_tx,
                control_task,
                pty_task,
                control_tls_task,
                pty_tls_task,
                webhook_task: None,
                mcp_http_task,
                cron_task,
                otlp_task,
                _runtime_lock: runtime_lock,
            },
            pending_wh,
        ))
    }

    pub fn register_starter_bundles(&self) -> Vec<String> {
        let mut loaded = Vec::new();
        for (_fname, yaml) in EXAMPLE_BUNDLES {
            if let Ok(doc) = self.state.schemas.validate_bundle_yaml(yaml)
                && let Ok(sum) = self.state.store.lock().unwrap().register_bundle(yaml, &doc)
            {
                loaded.push(format!("{}@{}", sum.bundle_id, sum.version));
            }
        }
        loaded
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(mut wh) = self.webhook_task
            && tokio::time::timeout(Duration::from_secs(2), &mut wh)
                .await
                .is_err()
        {
            wh.abort();
            let _ = wh.await;
        }
        if let Some(mut mh) = self.mcp_http_task
            && tokio::time::timeout(Duration::from_secs(2), &mut mh)
                .await
                .is_err()
        {
            mh.abort();
            let _ = mh.await;
        }
        remove_path_no_symlink(&self.state.runtime_dir.join("mcp.json"));
        self.state
            .loop_supervisor
            .shutdown_and_drain(Duration::from_secs(3))
            .await;
        if let Some(mut ct) = self.control_tls_task
            && tokio::time::timeout(Duration::from_secs(2), &mut ct)
                .await
                .is_err()
        {
            ct.abort();
            let _ = ct.await;
        }
        if let Some(mut pt) = self.pty_tls_task
            && tokio::time::timeout(Duration::from_secs(2), &mut pt)
                .await
                .is_err()
        {
            pt.abort();
            let _ = pt.await;
        }
        remove_mtls_discovery(&self.state.runtime_dir);
        if let Some(ct) = self.control_task {
            let _ = ct.await;
        }
        if let Some(pt) = self.pty_task {
            let _ = pt.await;
        }
        let _ = self.cron_task.await;
        let _ = self.otlp_task.await;
    }
}

/// Options for running the daemon in the foreground (`lattice daemon start`).
pub struct StartOptions {
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub load_examples: bool,
    pub orchestrator_harness: Option<String>,
    pub no_orchestrator_bootstrap: bool,
    pub transport: DaemonTransport,
    pub port: u16,
    pub bind: String,
    pub tailcat_key: String,
    pub tailcat_key_file: Option<PathBuf>,
    pub tailcat_seed: Option<String>,
    pub tailcat_private_key: Option<String>,
    pub tailcat_preshared_key: Option<String>,
    pub mtls: DaemonMtlsOptions,
    pub webhook_port: Option<u16>,
    pub disable_webhooks: bool,
    pub profile: Option<String>,
    pub pair_window: String,
    pub allow_multi_pair: bool,
    pub max_remote_controllers: u32,
    pub derp_mode: Option<String>,
    pub derp_server: Option<String>,
    pub remote_ttl: Option<String>,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            data_dir: lattice_ipc::default_data_dir(),
            runtime_dir: lattice_ipc::default_runtime_dir(),
            load_examples: false,
            orchestrator_harness: None,
            no_orchestrator_bootstrap: false,
            transport: DaemonTransport::Tailcat,
            port: DEFAULT_TRANSPORT_PORT,
            bind: "127.0.0.1".to_string(),
            tailcat_key: "lattice".to_string(),
            tailcat_key_file: None,
            tailcat_seed: None,
            tailcat_private_key: None,
            tailcat_preshared_key: None,
            mtls: DaemonMtlsOptions::default(),
            webhook_port: None,
            disable_webhooks: false,
            profile: None,
            pair_window: "5m".to_string(),
            allow_multi_pair: false,
            max_remote_controllers: 1,
            derp_mode: None,
            derp_server: None,
            remote_ttl: None,
        }
    }
}

/// Start the daemon and block until SIGINT/SIGTERM, then shut down cleanly.
pub async fn run_daemon_foreground(mut opts: StartOptions) -> Result<(), Box<dyn std::error::Error>> {
    // Harden daemon process against same-UID ptrace / memory scraping (ADR-0024).
    let _ = lattice_core::platform::harden_process_anti_dump();

    // Enforce profile startup constraints before binding network ports.
    let startup_profile = opts
        .profile
        .as_deref()
        .and_then(lattice_storage::find_builtin_profile);
    if let Some(ref prof) = startup_profile {
        if prof.name == "lockdown" {
            opts.transport = DaemonTransport::TuiOnly;
        }
        if prof.mtls_required && opts.transport != DaemonTransport::TuiOnly {
            opts.mtls.enabled = true;
            opts.mtls.required = true;
        }
        if !prof.allow_public_derp
            && opts.transport == DaemonTransport::Tailcat
            && opts
                .derp_mode
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("public"))
                .unwrap_or(true)
        {
            opts.derp_mode = Some("private".to_string());
        }
    }

    // Validate port up-front BEFORE opening sockets when a network transport is enabled.
    let validated_port = match opts.transport {
        DaemonTransport::Tailcat | DaemonTransport::Ssh => {
            Some(validate_unprivileged_port(opts.port, current_process_is_root())?)
        }
        DaemonTransport::TuiOnly => None,
    };

    let data = opts.data_dir;
    let run = opts.runtime_dir;
    let daemon = RunningDaemon::start_with_options(
        &data,
        &run,
        opts.mtls,
        opts.webhook_port,
        opts.disable_webhooks,
        opts.transport == DaemonTransport::TuiOnly,
    )
    .await?;
    if opts.load_examples {
        let loaded = daemon.register_starter_bundles();
        if !loaded.is_empty() {
            println!("loaded starter bundles: {}", loaded.join(", "));
        }
    }
    if let Some(ref prof_name) = opts.profile {
        let apply_res = {
            let st = daemon.state.store.lock().unwrap();
            st.apply_security_profile(prof_name)
        };
        match apply_res {
            Ok((prof, _)) => {
                let _ = lattice_storage::append_audit_event(
                    lattice_storage::AuditSeverity::Info,
                    "profile.applied_startup",
                    "daemon",
                    None,
                    None,
                    "local",
                    "ok",
                    Some(&format!("applied security profile '{}'", prof.name)),
                );
                println!("applied security profile: {} ({})", prof.name, prof.scenario);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let effective_harness = opts.orchestrator_harness.unwrap_or_else(|| {
        daemon
            .state
            .store
            .lock()
            .unwrap()
            .load_settings()
            .ok()
            .and_then(|s| s["orchestrator_harness"].as_str().map(String::from))
            .unwrap_or_else(|| "codex".to_string())
    });
    if effective_harness != daemon.state.orchestrator.harness() {
        daemon
            .state
            .orchestrator
            .switch_harness(&effective_harness, false);
    }
    if !opts.no_orchestrator_bootstrap {
        match daemon.state.orchestrator.spawn_interactive_pty(120, 34) {
            Ok(v) => println!(
                "started live Orchestrator PTY (harness={effective_harness}, pid={:?})",
                v["pid"]
            ),
            Err(e) => eprintln!("warning: failed to start Orchestrator PTY ({effective_harness}): {e}"),
        }
    }

    // Activate at most ONE remote transport (default: Tailcat; `--ssh` enables SSH loopback host API
    // & disables Tailcat; `--tui-only` starts zero remote services and opens zero TCP/UDP ports).
    {
        let mut st = daemon.state.transport.lock().unwrap();
        st.mode = opts.transport;
        st.port = validated_port;
        st.bind = validated_port.map(|_| opts.bind.clone());
    }

    let mut managed_tailcat: Option<tokio::process::Child> = None;
    let mut started_ssh_host = false;

    match opts.transport {
        DaemonTransport::Tailcat => {
            let port = validated_port.unwrap_or(DEFAULT_TRANSPORT_PORT);
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lattice"));
            let mut cmd = tokio::process::Command::new(&exe);
            cmd.args([
                "tailcat",
                "serve",
                "--standalone",
                "--no-host",
                "--key",
                &opts.tailcat_key,
                "--port",
                &port.to_string(),
            ])
            .env("LATTICE_HOST_CHILD", "1")
            .env("LATTICE_RUNTIME_DIR", &run)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
            if let Some(ref kf) = opts.tailcat_key_file {
                cmd.arg("--key-file").arg(kf);
            }
            // Pass key secrets via child env (never argv) so they do not appear in `ps`.
            if let Some(ref seed) = opts.tailcat_seed {
                cmd.env("LATTICE_TAILCAT_SEED", seed);
            }
            if let Some(ref pk) = opts.tailcat_private_key {
                cmd.env("LATTICE_TAILCAT_PRIVATE_KEY", pk);
            }
            if let Some(ref psk) = opts.tailcat_preshared_key {
                cmd.env("LATTICE_TAILCAT_PSK", psk);
            }
            cmd.arg("--pair-window").arg(&opts.pair_window);
            if opts.allow_multi_pair {
                cmd.arg("--allow-multi-pair");
            }
            cmd.arg("--max-remote-controllers")
                .arg(opts.max_remote_controllers.to_string());
            if let Some(ref dm) = opts.derp_mode {
                cmd.env("LATTICE_TAILCAT_DERP_MODE", dm);
            }
            if let Some(ref ds) = opts.derp_server {
                cmd.env("LATTICE_TAILCAT_DERP_SERVER", ds);
            }
            if let Some(ref ttl) = opts.remote_ttl {
                cmd.arg("--ttl").arg(ttl);
            }
            match cmd.spawn() {
                Ok(mut child) => {
                    let transport_ref = daemon.state.transport.clone();
                    if let Some(stdout) = child.stdout.take() {
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(stdout).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                if let Ok(v) = serde_json::from_str::<Value>(&line)
                                    && let Some(addr) = v["listenAddr"].as_str()
                                {
                                    transport_ref.lock().unwrap().tailcat_address =
                                        Some(addr.to_string());
                                    println!("tailcat transport ready: {addr} (forwarding -> 127.0.0.1:{port})");
                                }
                            }
                        });
                    }
                    let err_ref = daemon.state.transport.clone();
                    if let Some(stderr) = child.stderr.take() {
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(stderr).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    err_ref.lock().unwrap().tailcat_error =
                                        Some(trimmed.to_string());
                                }
                            }
                        });
                    }
                    managed_tailcat = Some(child);
                }
                Err(e) => {
                    daemon.state.transport.lock().unwrap().tailcat_error =
                        Some(format!("failed to spawn tailcat transport: {e}"));
                    eprintln!("warning: failed to start Tailcat transport: {e}");
                }
            }
            println!(
                "lattice daemon listening on {} and {} (transport=tailcat, tailcat=on, ssh=off, port={port}, privileged_port_22=disabled, data_dir={}, pid={})",
                run.join("control.sock").display(),
                run.join("pty.sock").display(),
                data.display(),
                std::process::id()
            );
        }
        DaemonTransport::Ssh => {
            let port = validated_port.unwrap_or(DEFAULT_TRANSPORT_PORT);
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lattice"));
            let out = tokio::process::Command::new(&exe)
                .args([
                    "--runtime-dir",
                    &run.display().to_string(),
                    "--data-dir",
                    &data.display().to_string(),
                    "host",
                    "start",
                    "--bind",
                    &opts.bind,
                    "--port",
                    &port.to_string(),
                    "--json",
                ])
                .env("LATTICE_HOST_CHILD", "1")
                .output()
                .await;
            match out {
                Ok(res) if res.status.success() => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&res.stdout) {
                        started_ssh_host = v["started"].as_bool().unwrap_or(false);
                        daemon.state.transport.lock().unwrap().host_api_started = started_ssh_host;
                    }
                }
                Ok(res) => {
                    let msg = String::from_utf8_lossy(&res.stderr).trim().to_string();
                    if !msg.is_empty() {
                        eprintln!("warning: SSH loopback host API note: {msg}");
                    }
                }
                Err(e) => {
                    eprintln!("warning: failed to start SSH loopback host API: {e}");
                }
            }
            println!(
                "lattice daemon listening on {} and {} (transport=ssh, ssh=on, tailcat=off, host_api={}:{port}, privileged_port_22=disabled, data_dir={}, pid={})",
                run.join("control.sock").display(),
                run.join("pty.sock").display(),
                opts.bind,
                data.display(),
                std::process::id()
            );
        }
        DaemonTransport::TuiOnly => {
            println!(
                "lattice daemon listening on {} and {} (transport=tui_only, tailcat=off, ssh=off, network_ports=none, data_dir={}, pid={})",
                run.join("control.sock").display(),
                run.join("pty.sock").display(),
                data.display(),
                std::process::id()
            );
        }
    }

    let hot_reload_notify = daemon.state.hot_reload_notify.clone();
    #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
    let mut do_hot_reload = false;
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sigusr2 =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
            _ = sigusr2.recv() => {
                do_hot_reload = true;
            }
            _ = hot_reload_notify.notified() => {
                do_hot_reload = true;
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = hot_reload_notify.notified() => {}
        }
    }

    if let Some(mut tc) = managed_tailcat {
        let _ = tc.kill().await;
        let _ = tc.wait().await;
    }
    if started_ssh_host {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lattice"));
        let _ = tokio::process::Command::new(&exe)
            .args(["--runtime-dir", &run.display().to_string(), "host", "stop"])
            .output()
            .await;
    }

    #[cfg(unix)]
    if do_hot_reload {
        use std::os::unix::process::CommandExt;

        let pty_handle = daemon.state.pty.clone();
        let preserved_token = daemon.state.control_token.clone();
        let target_bin = daemon
            .state
            .hot_reload_target
            .lock()
            .unwrap()
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| PathBuf::from("lattice"));
        // Capture latest session.json BEFORE shutting down storage/sockets
        let cap_d = data.clone();
        let cap_p = pty_handle.clone();
        let _ = tokio::task::spawn_blocking(move || session::capture(&cap_d, &cap_p)).await;

        // Shut down sockets, locks, and Fjall cleanly WITHOUT calling `pty.kill_all()`!
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), daemon.shutdown()).await;

        // Duplicate every live PTY master FD with FD_CLOEXEC cleared microseconds before `execv`
        let seats = pty_handle.prepare_hot_reload_handoff();
        let manifest = HotReloadManifest {
            control_token: preserved_token,
            seats,
        };
        let manifest_path = run.join("hot-reload.json");
        if let Ok(bytes) = serde_json::to_vec(&manifest) {
            let _ = lattice_core::platform::write_private_atomic(&manifest_path, &bytes);
        }

        let orig_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let err = std::process::Command::new(&target_bin)
            .args(&orig_args)
            .env("LATTICE_HOT_RELOAD_MANIFEST", &manifest_path)
            .exec();
        drop(pty_handle);
        let _ = fs::remove_file(&manifest_path);
        return Err(format!(
            "hot-reload exec({}) failed: {err}",
            target_bin.display()
        )
        .into());
    }

    daemon.state.pty.kill_all();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), daemon.shutdown()).await;
    Ok(())
}

fn ensure_hotwash_registered_if_needed(state: &DaemonState, bundle_id: &str) -> Result<(), String> {
    if bundle_id != "lattice.hotwash" {
        return Ok(());
    }
    let already = {
        state
            .store
            .lock()
            .unwrap()
            .get_bundle("lattice.hotwash", Some("1.1.0"))
            .is_ok()
    };
    if !already {
        let doc = state
            .schemas
            .validate_bundle_yaml(HOTWASH_BUNDLE_YAML)
            .map_err(|e| e.to_string())?;
        let _ = state
            .store
            .lock()
            .unwrap()
            .register_bundle(HOTWASH_BUNDLE_YAML, &doc);
    }
    Ok(())
}

fn is_valid_safe_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= 128
        && run_id != "."
        && run_id != ".."
        && !run_id.contains("..")
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn adapter_seat_run_id(store: &Storage, seat_id: &str) -> Option<String> {
    if let Ok(seat) = store.get_seat(seat_id)
        && let Some(rid) = seat["run_id"].as_str().filter(|s| !s.is_empty())
    {
        return Some(rid.to_string());
    }
    seat_id.split_once(':').map(|(r, _)| r.to_string())
}

fn redact_settings_for_rpc(mut val: Value) -> Value {
    if let Some(obj) = val.as_object_mut() {
        let has_hdrs = obj
            .get("otlp_export_headers")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        obj.insert("otlp_export_headers_set".to_string(), json!(has_hdrs));
        if has_hdrs {
            obj.insert("otlp_export_headers".to_string(), json!("[REDACTED]"));
        }
    }
    val
}

const ALLOWED_SETTINGS_KEYS: &[&str] = &[
    "theme",
    "orchestrator_harness",
    "orchestrator_model",
    "orchestrator_reasoning_effort",
    "orchestrator_profile_prefs",
    "worker_harness_override",
    "seat_default_harness",
    "seat_default_model",
    "seat_allowed_harnesses",
    "animation_mode",
    "semantic_memory_enabled",
    "cron_scheduler_enabled",
    "hotwash_enabled",
    "hotwash_harness",
    "hotwash_model",
    "memory_retention_days",
    "memory_hot_to_cold_days",
    "memory_cold_rolloff_days",
    "trace_retention_days",
    "trace_max_spans",
    "otlp_ingest_enabled",
    "otlp_ingest_port",
    "otlp_export_enabled",
    "otlp_export_preset",
    "otlp_export_endpoint",
    "otlp_export_headers",
    "eval_judge_harness",
    "eval_judge_model",
    "eval_judge_fallback_log",
    "eval_live_enabled",
    "mtls_enabled",
    "mtls_required",
    "mtls_strict_web",
    "mtls_tls_dir",
    "mtls_vault_ca",
    "mtls_vault_cert",
    "mtls_vault_key",
    "webhook_ingest_enabled",
    "webhook_ingest_port",
    "webhook_ingest_bind",
];

/// Cryptographically verified transport provenance of an inbound control RPC connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportProvenance {
    /// Local Unix domain socket connection verified to share the daemon's UID.
    UnixSameUid(u32),
    /// Local loopback TCP connection (Windows non-mTLS local IPC) authenticated via user-private `control.token`.
    LoopbackToken,
    /// Loopback TLS 1.3 mTLS connection presenting a verified local CLI/TUI client certificate.
    LoopbackMtlsCli(String),
    /// Loopback TLS 1.3 mTLS connection presenting a verified local Web UI / Hub certificate.
    /// Treated as local (asymmetric Mesh RBAC does not block local Web UI actions unless
    /// `_mesh_remote: true` or remote role/client_name is set), while STILL rejected for
    /// CLI-only `policy.set` / `policy.reset`.
    LoopbackMtlsUi(String),
    /// Non-loopback or non-local mTLS peer connection (e.g., remote mesh peer certificate).
    MtlsRemotePeer(String),
}

fn encode_cert_der_to_pem(der: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut pem = String::with_capacity(b64.len() + 64);
    pem.push_str("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("ascii base64"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn is_local_cli_cert_cn(cn: &str) -> bool {
    let lower = cn.trim().to_ascii_lowercase();
    lower == "cli"
        || lower == "tui"
        || lower == "lattice-cli"
        || lower == "lattice-tui"
        || lower.starts_with("lattice-cli.")
        || lower.starts_with("lattice-tui.")
        || lower.starts_with("cli.")
        || lower.starts_with("tui.")
}

fn is_local_ui_cert_cn(cn: &str) -> bool {
    let lower = cn.trim().to_ascii_lowercase();
    lower == "ui"
        || lower == "lattice-ui"
        || lower.starts_with("lattice-ui.")
        || lower.starts_with("ui.")
        || lower == "hub"
        || lower == "lattice-hub"
        || lower.starts_with("lattice-hub.")
}

fn classify_mtls_provenance(is_loopback: bool, peer_cert_der: Option<&[u8]>) -> TransportProvenance {
    let cn = peer_cert_der
        .map(encode_cert_der_to_pem)
        .and_then(|pem| inspect_cert_pem(&pem).ok())
        .map(|meta| meta.subject_cn)
        .unwrap_or_default();
    if is_loopback && is_local_cli_cert_cn(&cn) {
        TransportProvenance::LoopbackMtlsCli(cn)
    } else if is_loopback && is_local_ui_cert_cn(&cn) {
        TransportProvenance::LoopbackMtlsUi(cn)
    } else {
        TransportProvenance::MtlsRemotePeer(cn)
    }
}

#[cfg(unix)]
async fn handle_connection(stream: UnixStream, state: DaemonState) {
    let peer_uid = match verify_same_user_peer(&stream) {
        Ok(uid) => uid,
        Err(_) => return,
    };
    handle_control_client_io(
        stream,
        peer_uid,
        TransportProvenance::UnixSameUid(peer_uid),
        state,
    )
    .await;
}

async fn handle_control_client_io<S>(
    stream: S,
    peer_uid: u32,
    provenance: TransportProvenance,
    state: DaemonState,
)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut role = ClientRole::Unauthenticated;
    let mut auth_role = String::new();
    let mut client_name = String::new();
    let mut _mcp_session_guard: Option<lattice_runtime::SeatSessionGuard> = None;

    // Full-duplex response writer channel so once authenticated, multiple pipelined RPCs on the
    // same persistent `control.sock` connection (e.g. concurrent `msg.wait` + `msg.send` or
    // mutual `agent.ask`) execute concurrently with ZERO head-of-line blocking!
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::channel::<String>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(line) = resp_rx.recv().await {
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if write_half.write_all(b"\n").await.is_err() {
                break;
            }
            if write_half.flush().await.is_err() {
                break;
            }
        }
    });
    let in_flight_sem = Arc::new(tokio::sync::Semaphore::new(256));
    let mut in_flight_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    loop {
        use tokio::io::AsyncReadExt;
        let is_unauth = matches!(role, ClientRole::Unauthenticated);
        let line_cap = if is_unauth {
            8 * 1024
        } else {
            MAX_JSONRPC_LINE_BYTES
        };
        let mut line_bytes = Vec::new();
        let mut limited = (&mut reader).take((line_cap + 1) as u64);
        let read_res = if is_unauth {
            match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                limited.read_until(b'\n', &mut line_bytes),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => break,
            }
        } else {
            limited.read_until(b'\n', &mut line_bytes).await
        };
        let n = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if n > line_cap || line_bytes.len() > line_cap {
            let err = jsonrpc_err(Value::Null, ERR_PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", None);
            let _ = resp_tx.send(err.to_string()).await;
            break;
        }
        let line = match String::from_utf8(line_bytes) {
            Ok(s) => s,
            Err(_) => {
                let err = jsonrpc_err(Value::Null, ERR_PARSE, "Parse error: invalid UTF-8", None);
                let _ = resp_tx.send(err.to_string()).await;
                continue;
            }
        };
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_err(Value::Null, ERR_PARSE, format!("Parse error: {e}"), None);
                let _ = resp_tx.send(err.to_string()).await;
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        if is_unauth || method == "auth.hello" {
            let auth_mcp_seat = if is_unauth && method == "auth.hello" {
                params
                    .get("mcp_seat_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            } else {
                None
            };
            let resp = dispatch(
                &mut role,
                &mut auth_role,
                &mut client_name,
                peer_uid,
                &provenance,
                id,
                &method,
                params,
                &state,
            )
            .await;
            if is_unauth
                && matches!(role, ClientRole::Control)
                && let Some(sid) = auth_mcp_seat
            {
                _mcp_session_guard = Some(state.mailbox_hub.register_mcp_session(&sid));
            }
            if resp_tx.send(resp.to_string()).await.is_err() {
                break;
            }
            if (is_unauth && matches!(role, ClientRole::Unauthenticated) && method == "auth.hello")
                || resp
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(|c| c.as_i64())
                    == Some(ERR_SEAT_TOKEN_REVOKED as i64)
            {
                break;
            }
        } else {
            in_flight_tasks.retain(|h| !h.is_finished());
            let Ok(permit) = in_flight_sem.clone().acquire_owned().await else {
                break;
            };
            let mut task_role = match &role {
                ClientRole::Unauthenticated => ClientRole::Unauthenticated,
                ClientRole::Control => ClientRole::Control,
                ClientRole::Adapter {
                    seat_id,
                    instance_id,
                } => ClientRole::Adapter {
                    seat_id: seat_id.clone(),
                    instance_id: instance_id.clone(),
                },
            };
            let mut task_auth_role = auth_role.clone();
            let mut task_client_name = client_name.clone();
            let task_prov = provenance.clone();
            let task_state = state.clone();
            let task_tx = resp_tx.clone();
            in_flight_tasks.push(tokio::spawn(async move {
                let _permit = permit;
                let resp = dispatch(
                    &mut task_role,
                    &mut task_auth_role,
                    &mut task_client_name,
                    peer_uid,
                    &task_prov,
                    id,
                    &method,
                    params,
                    &task_state,
                )
                .await;
                let _ = task_tx.send(resp.to_string()).await;
            }));
        }
    }

    for h in in_flight_tasks {
        h.abort();
    }
    drop(resp_tx);
    let _ = writer_task.await;
}

/// Returns `true` ONLY for local CLI/TUI control connections (`ClientRole::Control`)
/// over a local transport (`UnixSameUid` or `LoopbackMtlsCli`) whose `auth_role` is strictly
/// `"cli"` or `"tui"` and whose `client_name` is NOT a Web UI, Hub, control-bus, proxy,
/// browser, adapter, or remote mesh peer.
pub fn is_local_cli_control(
    is_control_role: bool,
    auth_role: &str,
    client_name: &str,
    provenance: &TransportProvenance,
) -> bool {
    if !is_control_role {
        return false;
    }
    if !matches!(
        provenance,
        TransportProvenance::UnixSameUid(_)
            | TransportProvenance::LoopbackToken
            | TransportProvenance::LoopbackMtlsCli(_)
    ) {
        return false;
    }
    let role_lower = auth_role.trim().to_ascii_lowercase();
    if !matches!(role_lower.as_str(), "cli" | "tui") {
        return false;
    }
    let lower = client_name.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with("web")
        || lower.starts_with("mesh")
        || lower.starts_with("remote")
        || lower.starts_with("adapter")
    {
        return false;
    }
    !matches!(
        lower.as_str(),
        "web"
            | "web-ui"
            | "webui"
            | "control-bus"
            | "hub"
            | "mesh"
            | "remote"
            | "proxy"
            | "browser"
            | "adapter"
    )
}

pub fn is_remote_mesh_request(
    auth_role: &str,
    client_name: &str,
    provenance: &TransportProvenance,
    params: &Value,
) -> bool {
    if matches!(provenance, TransportProvenance::MtlsRemotePeer(_)) {
        return true;
    }
    let role_lower = auth_role.trim().to_ascii_lowercase();
    if role_lower.starts_with("mesh") || role_lower.starts_with("remote") {
        return true;
    }
    let lower = client_name.trim().to_ascii_lowercase();
    if lower.starts_with("mesh") || lower.starts_with("remote") {
        return true;
    }
    params
        .get("_mesh_remote")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn policy_get_payload(store: &Storage, policy: &MeshRbacPolicy) -> Value {
    json!({
        "ok": true,
        "local_only_mutation": !policy.policy_remote_update,
        "can_remote_update": policy.policy_remote_update,
        "policy_read": policy.policy_read,
        "machine_id": store.local_machine_id(),
        "policy": policy,
        "entries": policy.to_entries(),
        "enabled_count": policy.enabled_count(),
        "total_count": MeshRbacPolicy::total_count(),
        "updated_hint": if policy.policy_remote_update {
            "Remote & Web UI policy updates enabled (policy_remote_update=on)"
        } else {
            "Modify locally via: lattice policy set <feature> on|off (or enable remote updates via: lattice policy set policy_remote_update on)"
        },
    })
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    role: &mut ClientRole,
    auth_role: &mut String,
    client_name: &mut String,
    peer_uid: u32,
    provenance: &TransportProvenance,
    id: Value,
    method: &str,
    mut params: Value,
    state: &DaemonState,
) -> Value {
    if let ClientRole::Adapter {
        seat_id,
        instance_id,
    } = &*role
    {
        let active = state
            .store
            .lock()
            .unwrap()
            .is_seat_instance_active(instance_id)
            .unwrap_or(false);
        if !active {
            pause_loops_for_seat(state, seat_id);
            return jsonrpc_err(id, ERR_SEAT_TOKEN_REVOKED, "SEAT_TOKEN_REVOKED", None);
        }
    }
    let is_remote_mesh = is_remote_mesh_request(auth_role, client_name, provenance, &params);
    if let Some(obj) = params.as_object_mut() {
        obj.remove("_mesh_remote");
    }
    if !matches!(*role, ClientRole::Unauthenticated) && is_remote_mesh {
        if MeshRbacPolicy::is_remote_always_allowed_rpc(method) {
            // Read-only health/policy/info/auth RPCs are always permitted.
        } else if MeshRbacPolicy::is_remote_always_forbidden_rpc(method) {
            return jsonrpc_err(
                id,
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: RPC '{method}' is local-only and forbidden for remote mesh peers"
                ),
                None,
            );
        } else {
            let required_policies =
                MeshRbacPolicy::required_policies_for_rpc_with_params(method, &params);
            if required_policies.is_empty() {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: unmapped RPC '{method}' is denied for remote mesh peers"
                    ),
                    None,
                );
            }
            let policy = state.concurrent_store.get_mesh_policy().ok();
            let Some(policy) = policy else {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: unable to load local mesh policy for RPC '{method}'"
                    ),
                    None,
                );
            };
            for policy_key in required_policies {
                if !policy.get_feature(policy_key).unwrap_or(false) {
                    let msg = match policy_key {
                        "policy_read" => {
                            "Reading machine policies is disabled for this machine (policy_read=off).".to_string()
                        }
                        "policy_remote_update" => {
                            "Remote policy updates are disabled for this machine (policy_remote_update=off). Run `lattice policy set policy_remote_update on` locally to allow.".to_string()
                        }
                        "system_remote_upgrade" => {
                            "Remote CLI upgrades are disabled for this machine (system_remote_upgrade=off). Run `lattice policy set system_remote_upgrade on` locally to allow.".to_string()
                        }
                        _ => format!(
                            "FORBIDDEN_SCOPE: remote mesh access to '{method}' is disabled by local policy '{policy_key}' (enable locally via: lattice policy set {policy_key} on)"
                        ),
                    };
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        msg,
                        Some(json!({ "policy_key": policy_key })),
                    );
                }
            }
        }
    } else if !matches!(*role, ClientRole::Unauthenticated) {
        // Anti-exfiltration / transfer guard: enforce `files_download` and `files_upload`
        // UNCONDITIONALLY for ALL authenticated callers (including local Web UI, CLI, and adapters)
        // on `artifact.read` and any transfer RPC so `files_download=off` / `files_upload=off`
        // cannot be bypassed locally or remotely.
        let required_policies =
            MeshRbacPolicy::required_policies_for_rpc_with_params(method, &params);
        let transfer_policies: Vec<&'static str> = required_policies
            .into_iter()
            .filter(|p| matches!(*p, "files_download" | "files_upload"))
            .collect();
        if !transfer_policies.is_empty() {
            let policy = state.concurrent_store.get_mesh_policy().ok();
            let Some(policy) = policy else {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: unable to load local transfer policy for RPC '{method}'"
                    ),
                    None,
                );
            };
            for policy_key in transfer_policies {
                if !policy.get_feature(policy_key).unwrap_or(false) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        format!(
                            "FORBIDDEN_SCOPE: access to '{method}' is disabled by local policy '{policy_key}' (enable locally via: lattice policy set {policy_key} on)"
                        ),
                        None,
                    );
                }
            }
        }
    }
    // Centralized, anti-pivot-hardened cross-machine RPC forwarding for pane/tab/workspace/DAG
    // operations when `params.machine` or `params.target_machine` targets a remote connected node.
    const REMOTE_FORWARDABLE_METHODS: &[&str] = &[
        "session.get",
        "session.workspace.open",
        "session.workspace.list",
        "session.workspace.rename",
        "session.workspace.move",
        "session.workspace.close",
        "session.tab.open",
        "session.tab.rename",
        "session.tab.move",
        "session.tab.close",
        "session.pane.open",
        "agent.open",
        "agent.spawn",
        "session.pane.list",
        "session.pane.get",
        "session.pane.read",
        "agent.read",
        "session.pane.send_text",
        "session.pane.send_keys",
        "session.pane.run",
        "session.pane.resize",
        "session.pane.rename",
        "session.pane.close",
        "session.pane.respawn",
        "pane.respawn",
        "session.pane.move",
        "session.focus",
        "seat.spawn",
        "seat.list",
        "seat.status",
        "seat.wait",
        "seat.read",
        "seat.stop",
        "dag.create",
        "dag.set",
        "dag.update",
        "dag.rework",
        "dag.batch",
        "dag.status",
        "dag.get",
        "dag.ready",
        "dag.path",
        "dag.list",
        "dag.reset",
        "dag.delete",
        "dag.artifact_attach",
        "dag.inspect",
        "dag.export",
        "fs.write_file",
        "service.probe",
        "code.exec",
        "code.diff",
        "benchmark.run",
    ];
    if !matches!(*role, ClientRole::Unauthenticated)
        && REMOTE_FORWARDABLE_METHODS.contains(&method)
        && let Some(target_machine) = params
            .get("machine")
            .or_else(|| params.get("target_machine"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && !target_machine.eq_ignore_ascii_case("local")
        && !target_machine.eq_ignore_ascii_case(&state.local_machine_id)
    {
        if is_remote_mesh {
            return jsonrpc_err(
                id,
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_REMOTE_PIVOT: remote mesh peer cannot forward '{method}' to '{target_machine}'"
                ),
                None,
            );
        }
        if !matches!(*role, ClientRole::Control) {
            return jsonrpc_err(
                id,
                ERR_FORBIDDEN_SCOPE,
                format!("FORBIDDEN_SCOPE: adapter cannot invoke '{method}' on remote machine '{target_machine}'"),
                None,
            );
        }
        let mut fwd_params = params.clone();
        if let Some(obj) = fwd_params.as_object_mut() {
            obj.remove("machine");
            obj.remove("target_machine");
            obj.remove("_mesh_remote");
        }
        return match state
            .federation
            .rpc_remote(target_machine, method, fwd_params)
            .await
        {
            Ok(mut res) => {
                if let Some(obj) = res.as_object_mut() {
                    obj.entry("machine".to_string())
                        .or_insert_with(|| json!(target_machine));
                }
                jsonrpc_ok(id, res)
            }
            Err(err) => jsonrpc_err(id, err.code as i32, err.message, err.data),
        };
    }

    match (&*role, method) {
        (ClientRole::Unauthenticated, "auth.hello") => {
            let req_role = params.get("role").and_then(|v| v.as_str()).unwrap_or("");
            match req_role {
                "tui" | "cli" | "web" | "web-ui" | "webui" | "control-bus" | "hub" => {
                    let tok = params
                        .get("control_token")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if lattice_ipc::constant_time_eq(tok.as_bytes(), state.control_token.as_bytes()) {
                        let resolved_client = params
                            .get("client_name")
                            .or_else(|| params.get("client"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(req_role);
                        *role = ClientRole::Control;
                        *auth_role = req_role.to_string();
                        *client_name = resolved_client.to_string();
                        jsonrpc_ok(
                            id,
                            json!({
                                "authenticated": true,
                                "protocol_version": PROTOCOL_VERSION,
                                "role": req_role,
                                "client_name": resolved_client,
                                "peer_uid": peer_uid,
                            }),
                        )
                    } else {
                        jsonrpc_err(id, ERR_UNAUTHENTICATED, "UNAUTHENTICATED", None)
                    }
                }
                "adapter" => {
                    let seat_id = params.get("seat_id").and_then(|v| v.as_str()).unwrap_or("");
                    let seat_token = params
                        .get("seat_token")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let verified = state
                        .store
                        .lock()
                        .unwrap()
                        .verify_seat_token(seat_id, seat_token);
                    match verified {
                        Ok(Some(instance_id)) => {
                            *role = ClientRole::Adapter {
                                seat_id: seat_id.to_string(),
                                instance_id: instance_id.clone(),
                            };
                            *auth_role = "adapter".to_string();
                            *client_name = "adapter".to_string();
                            jsonrpc_ok(
                                id,
                                json!({
                                    "authenticated": true,
                                    "protocol_version": PROTOCOL_VERSION,
                                    "role": "adapter",
                                    "scoped_seat_id": seat_id,
                                    "instance_id": instance_id,
                                }),
                            )
                        }
                        _ => jsonrpc_err(id, ERR_UNAUTHENTICATED, "UNAUTHENTICATED", None),
                    }
                }
                _ => jsonrpc_err(id, ERR_INVALID_PARAMS, "Invalid auth.hello role", None),
            }
        }
        (ClientRole::Unauthenticated, _) => {
            jsonrpc_err(id, ERR_UNAUTHENTICATED, "UNAUTHENTICATED", None)
        }

        // Health RPCs (all authenticated roles)
        (_, "system.ping") => jsonrpc_ok(
            id,
            json!({
                "ok": true,
                "protocol_version": PROTOCOL_VERSION,
                "daemon_time": now_rfc3339(),
            }),
        ),
        (ClientRole::Control, "session.get") => {
            jsonrpc_ok(id, session::to_json(&session::load(&state.data_dir)))
        }
        (ClientRole::Control, "session.workspace.open") => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            jsonrpc_ok(
                id,
                session::open_workspace(&state.data_dir, &state.runtime_dir, &state.pty, name, cwd),
            )
        }
        (ClientRole::Control, "session.workspace.rename") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match session::rename_workspace(&state.data_dir, workspace_id, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.workspace.move") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let direction = params.get("direction").and_then(|v| v.as_str()).unwrap_or("");
            match session::move_workspace(&state.data_dir, workspace_id, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.workspace.close") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let data = state.data_dir.clone();
            let doomed_seats: Vec<String> = {
                let doc = session::load_arc(&data);
                doc.workspaces
                    .iter()
                    .find(|w| w.id == workspace_id || w.name.eq_ignore_ascii_case(workspace_id))
                    .map(|w| {
                        w.tabs
                            .iter()
                            .flat_map(|t| t.panes.iter())
                            .map(|p| p.seat_id.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            match session::close_workspace(&data, &state.runtime_dir, &state.pty, workspace_id) {
                Ok(v) => {
                    for sid in &doomed_seats {
                        pause_loops_for_seat(state, sid);
                        state.mailbox_hub.mark_seat_closed(sid);
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "machines.list") => {
            let peers = if is_remote_mesh {
                Vec::new()
            } else {
                state.federation.list_peers().await
            };
            let list: Vec<Value> = peers
                .into_iter()
                .map(|p| {
                    json!({
                        "id": p.machine_id,
                        "machine_id": p.machine_id,
                        "name": p.machine_name,
                        "status": "connected",
                    })
                })
                .collect();
            jsonrpc_ok(
                id,
                json!({
                    "local": {
                        "id": "local",
                        "machine_id": state.local_machine_id,
                        "status": "connected",
                    },
                    "machines": list,
                    "count": list.len(),
                }),
            )
        }
        (ClientRole::Control, "session.tab.open") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let program = params.get("program").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let extra_args = params.get("args").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect::<Vec<_>>()
            });
            let initial_size = match (
                params.get("cols").and_then(|v| v.as_u64()),
                params.get("rows").and_then(|v| v.as_u64()),
            ) {
                (Some(c), Some(r)) if c >= 10 && r >= 4 => {
                    Some((c.clamp(10, 512) as u16, r.clamp(4, 256) as u16))
                }
                _ => None,
            };
            let data_dir = state.data_dir.clone();
            let runtime_dir = state.runtime_dir.clone();
            let pty = state.pty.clone();
            let res = tokio::task::spawn_blocking(move || {
                session::open_tab_with_size(
                    &data_dir,
                    &runtime_dir,
                    &pty,
                    &workspace_id,
                    &name,
                    &cwd,
                    &program,
                    extra_args,
                    initial_size,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("open_tab task failed: {e}")));
            match res {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.tab.rename") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match session::rename_tab(&state.data_dir, workspace_id, tab_id, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.tab.move") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let target_ws = params.get("target_workspace_id").and_then(|v| v.as_str());
            let direction = params.get("direction").and_then(|v| v.as_str());
            match session::move_tab(&state.data_dir, workspace_id, tab_id, target_ws, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.tab.close") => {
            let mut workspace_id = params
                .get("workspace_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut tab_id = params
                .get("tab_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if (workspace_id.is_empty() || tab_id.is_empty())
                && let Some(target) = params.get("target").and_then(|v| v.as_str())
            {
                let parts: Vec<&str> = target.split(':').collect();
                if parts.len() >= 2 {
                    if workspace_id.is_empty() {
                        workspace_id = parts[0].to_string();
                    }
                    if tab_id.is_empty() {
                        tab_id = parts[1].to_string();
                    }
                }
            }
            let workspace_id = workspace_id.as_str();
            let tab_id = tab_id.as_str();
            let data = state.data_dir.clone();
            let doomed_seats: Vec<String> = {
                let doc = session::load_arc(&data);
                doc.workspaces
                    .iter()
                    .find(|w| w.id == workspace_id || w.name.eq_ignore_ascii_case(workspace_id))
                    .and_then(|w| {
                        w.tabs
                            .iter()
                            .find(|t| t.id == tab_id || t.name.eq_ignore_ascii_case(tab_id))
                    })
                    .map(|t| t.panes.iter().map(|p| p.seat_id.clone()).collect())
                    .unwrap_or_default()
            };
            match session::close_tab(&data, &state.runtime_dir, &state.pty, workspace_id, tab_id) {
                Ok(v) => {
                    for sid in &doomed_seats {
                        pause_loops_for_seat(state, sid);
                        state.mailbox_hub.mark_seat_closed(sid);
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.workspace.list") => {
            let doc = session::load_arc(&state.data_dir);
            let workspaces: Vec<Value> = doc
                .workspaces
                .iter()
                .map(|w| {
                    let pane_count: usize = w.tabs.iter().map(|t| t.panes.len()).sum();
                    json!({
                        "id": w.id,
                        "name": w.name,
                        "cwd": w.cwd,
                        "tab_count": w.tabs.len(),
                        "pane_count": pane_count,
                        "active_tab": w.active_tab,
                    })
                })
                .collect();
            jsonrpc_ok(
                id,
                json!({
                    "ok": true,
                    "workspaces": workspaces,
                    "version": doc.version,
                }),
            )
        }
        (ClientRole::Control, "agent.open" | "agent.spawn") => {
            let harness = params
                .get("harness")
                .or_else(|| params.get("program"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("opencode")
                .to_string();
            let workspace_req = params
                .get("workspace")
                .or_else(|| params.get("workspace_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let name = params
                .get("name")
                .or_else(|| params.get("label"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| harness.clone());
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_default();
            let prompt = params
                .get("prompt")
                .or_else(|| params.get("command"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            let doc = session::load_arc(&state.data_dir);
            let target_ws = workspace_req
                .as_deref()
                .and_then(|wq| {
                    doc.workspaces
                        .iter()
                        .find(|w| w.id == wq || w.name.eq_ignore_ascii_case(wq))
                })
                .or_else(|| doc.workspaces.first());

            let data_dir = state.data_dir.clone();
            let runtime_dir = state.runtime_dir.clone();
            let pty = state.pty.clone();
            let harness_c = harness.clone();
            let name_c = name.clone();
            let cwd_c = cwd.clone();
            let opened_res = if let Some(ws) = target_ws {
                let ws_id = ws.id.clone();
                let tab_id = ws
                    .tabs
                    .get(ws.active_tab)
                    .or_else(|| ws.tabs.first())
                    .map(|t| t.id.clone())
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || {
                    session::open_pane_with_options(
                        &data_dir,
                        &runtime_dir,
                        &pty,
                        &ws_id,
                        &tab_id,
                        &cwd_c,
                        &harness_c,
                        Some(&name_c),
                        None,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("agent.open task failed: {e}")))
            } else {
                let ws_name = workspace_req.unwrap_or_else(|| name.clone());
                tokio::task::spawn_blocking(move || {
                    let ws_val =
                        session::open_workspace(&data_dir, &runtime_dir, &pty, &ws_name, &cwd_c);
                    let ws_id = ws_val["workspace_id"].as_str().unwrap_or("").to_string();
                    let tab_id = ws_val["tab_id"].as_str().unwrap_or("").to_string();
                    session::open_pane_with_options(
                        &data_dir,
                        &runtime_dir,
                        &pty,
                        &ws_id,
                        &tab_id,
                        &cwd_c,
                        &harness_c,
                        Some(&name_c),
                        None,
                    )
                })
                .await
                .unwrap_or_else(|e| Err(format!("agent.open task failed: {e}")))
            };

            match opened_res {
                Ok(mut v) => {
                    let seat_id = v["seat_id"].as_str().unwrap_or("").to_string();
                    if let Some(ref p_txt) = prompt
                        && !seat_id.is_empty()
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                        let _ = state.pty.write_paste(&seat_id, p_txt);
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        let _ = state.pty.write_input(&seat_id, b"\r");
                    }
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("ok".to_string(), json!(true));
                        obj.insert("harness".to_string(), json!(harness));
                        obj.insert("name".to_string(), json!(name));
                        if let (Some(w), Some(t), Some(p)) = (
                            obj.get("workspace_id").and_then(|x| x.as_str()).map(String::from),
                            obj.get("tab_id").and_then(|x| x.as_str()).map(String::from),
                            obj.get("pane_id").and_then(|x| x.as_str()).map(String::from),
                        ) {
                            let target = format!("{w}:{t}:{p}");
                            obj.entry("target".to_string()).or_insert_with(|| json!(target));
                            obj.entry("address".to_string()).or_insert_with(|| json!(target));
                        }
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.pane.open") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let program = params.get("program").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = params.get("name").and_then(|v| v.as_str()).map(String::from);
            let extra_args = params.get("args").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect::<Vec<_>>()
            });
            let initial_size = match (
                params.get("cols").and_then(|v| v.as_u64()),
                params.get("rows").and_then(|v| v.as_u64()),
            ) {
                (Some(c), Some(r)) if c >= 10 && r >= 4 => {
                    Some((c.clamp(10, 512) as u16, r.clamp(4, 256) as u16))
                }
                _ => None,
            };
            let data_dir = state.data_dir.clone();
            let runtime_dir = state.runtime_dir.clone();
            let pty = state.pty.clone();
            let res = tokio::task::spawn_blocking(move || {
                session::open_pane_with_size(
                    &data_dir,
                    &runtime_dir,
                    &pty,
                    &workspace_id,
                    &tab_id,
                    &cwd,
                    &program,
                    name.as_deref(),
                    extra_args,
                    initial_size,
                )
            })
            .await
            .unwrap_or_else(|e| Err(format!("open_pane task failed: {e}")));
            match res {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.list") => {
            jsonrpc_ok(id, session::list_panes(&state.data_dir, &state.pty))
        }
        (ClientRole::Control, "session.pane.get") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match session::get_pane(&state.data_dir, &state.pty, target) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.read" | "agent.read") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let opts = session::PaneReadOpts {
                source: params
                    .get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("auto")
                    .to_string(),
                format: params
                    .get("format")
                    .and_then(|v| v.as_str())
                    .unwrap_or("text")
                    .to_string(),
                lines: params
                    .get("lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                offset: params
                    .get("offset")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                all: params
                    .get("all")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                harvest_alt_screen: params
                    .get("harvest_alt_screen")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                query: params
                    .get("query")
                    .or_else(|| params.get("grep"))
                    .or_else(|| params.get("search"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                context_lines: params
                    .get("context_lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| (n as usize).min(20))
                    .unwrap_or(2),
                logical_lines: params
                    .get("logical_lines")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                strip_chrome: params
                    .get("strip_chrome")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            match session::read_pane_with_opts(
                &state.data_dir,
                &state.pty,
                Some(&state.concurrent_store),
                target,
                opts,
            ) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.send_text") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = params
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let submit = params
                .get("submit")
                .or_else(|| params.get("enter"))
                .or_else(|| params.get("press_enter"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let explicit_bracketed = params.get("bracketed").and_then(|v| v.as_bool());
            let use_bracketed = explicit_bracketed.unwrap_or_else(|| {
                if !submit {
                    return false;
                }
                let doc = session::load_arc(&state.data_dir);
                session::resolve_target(&doc, &target)
                    .map(|r| state.pty.bracketed_paste_enabled(&r.seat_id))
                    .unwrap_or(false)
            });
            match session::send_text(&state.data_dir, &state.pty, &target, &text, use_bracketed) {
                Ok(mut v) => {
                    if submit
                        && let Some(sid) = v.get("seat_id").and_then(|s| s.as_str())
                    {
                        // Always pause 100ms between paste/text and Enter (`\r`) so OpenCode/Ink/
                        // Claude/Codex TUIs never coalesce `\x1b[201~` and `\r` in a single read()
                        // and leave prompts stuck unsubmitted in the chat input box.
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        if let Err(e) = state.pty.write_input(sid, b"\r") {
                            return jsonrpc_err(id, ERR_CONFLICT, e.to_string(), None);
                        }
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("submitted".to_string(), json!(true));
                            obj.insert("bracketed".to_string(), json!(use_bracketed));
                        }
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.send_keys") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let keys: Vec<String> = params
                .get("keys")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            match session::send_keys(&state.data_dir, &state.pty, target, &keys) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.run") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let command = params
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let wait_ms = params
                .get("wait_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let res = if wait_ms > 0 {
                let data_dir = state.data_dir.clone();
                let pty = state.pty.clone();
                tokio::task::spawn_blocking(move || {
                    session::run_command_with_wait(&data_dir, &pty, &target, &command, wait_ms)
                })
                .await
                .unwrap_or_else(|e| Err(format!("pane.run wait task failed: {e}")))
            } else {
                session::run_command(&state.data_dir, &state.pty, &target, &command)
            };
            match res {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.resize") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120).clamp(1, 512) as u16;
            let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(36).clamp(1, 256) as u16;
            match session::resize_pane(&state.data_dir, &state.pty, target, cols, rows) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.rename") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            match session::rename_pane(&state.data_dir, target, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.pane.close") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let data_dir = state.data_dir.clone();
            let runtime_dir = state.runtime_dir.clone();
            let pty = state.pty.clone();
            let target_bg = target.clone();
            let res = tokio::task::spawn_blocking(move || {
                session::close_pane(&data_dir, &runtime_dir, &pty, &target_bg)
            })
            .await
            .unwrap_or_else(|e| Err(format!("close_pane task failed: {e}")));
            match res {
                Ok(v) => {
                    if let Some(closed_sid) = v.get("seat_id").and_then(|s| s.as_str()) {
                        pause_loops_for_seat(state, closed_sid);
                        state.mailbox_hub.mark_seat_closed(closed_sid);
                    } else if !target.trim().is_empty() {
                        pause_loops_for_seat(state, &target);
                        state.mailbox_hub.mark_seat_closed(&target);
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.pane.respawn" | "pane.respawn") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .or_else(|| params.get("pane_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match session::respawn_pane(&state.data_dir, &state.runtime_dir, &state.pty, target) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.move") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target_ws = params.get("target_workspace_id").and_then(|v| v.as_str());
            let direction = params.get("direction").and_then(|v| v.as_str());
            match session::move_pane(&state.data_dir, target, target_ws, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.focus") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str());
            let pane_id = params.get("pane_id").and_then(|v| v.as_str());
            match session::focus_pane(&state.data_dir, workspace_id, tab_id, pane_id) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }

        // TUI / CLI Control RPCs
        (ClientRole::Control, "system.info") => {
            let (
                unacked,
                sem_mem,
                cron_en,
                hot_count,
                cold_count,
                hot_days,
                cold_days,
                hw_en,
                hw_active,
                hw_harness,
                hw_model,
                trace_count,
                trace_bytes,
                trace_days,
                otlp_export_snap,
                mesh_policy,
            ) = {
                let st = state.store.lock().unwrap();
                let settings = st.load_settings().unwrap_or_default();
                let (hc, cc) = st.memory_tier_counts().unwrap_or((0, 0));
                let (tc, tb) = st.trace_stats().unwrap_or((0, 0));
                let sem_mem = settings["semantic_memory_enabled"]
                    .as_bool()
                    .unwrap_or(false);
                let cron_en = settings["cron_scheduler_enabled"]
                    .as_bool()
                    .unwrap_or(false);
                let hot_days = settings["memory_hot_to_cold_days"]
                    .as_u64()
                    .unwrap_or(lattice_storage::DEFAULT_HOT_TO_COLD_DAYS as u64)
                    as u32;
                let cold_days = settings["memory_cold_rolloff_days"]
                    .as_u64()
                    .unwrap_or(lattice_storage::DEFAULT_COLD_ROLLOFF_DAYS as u64)
                    as u32;
                let hw_en = settings["hotwash_enabled"].as_bool().unwrap_or(false);
                let hw_harness = settings["hotwash_harness"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
                    .unwrap_or_default();
                let hw_active = hw_en && !hw_harness.is_empty();
                let hw_model = settings["hotwash_model"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| "auto".to_string());
                let trace_days = settings["trace_retention_days"]
                    .as_u64()
                    .map(|v| (v as u32).clamp(1, lattice_storage::MAX_TRACE_RETENTION_DAYS))
                    .unwrap_or(lattice_storage::DEFAULT_TRACE_RETENTION_DAYS);
                (
                    st.recover_unacked_outbox_count().unwrap_or(0),
                    sem_mem,
                    cron_en,
                    hc,
                    cc,
                    hot_days,
                    cold_days,
                    hw_en,
                    hw_active,
                    hw_harness,
                    hw_model,
                    tc,
                    tb,
                    trace_days,
                    state.trace_bridge.export_snapshot(&st),
                    st.get_mesh_policy().unwrap_or_default(),
                )
            };
            let otlp_export_active = otlp_export_snap["active"].as_bool().unwrap_or(false);
            let otlp_ingest_ep = state.trace_bridge.ingest_endpoint();
            let transport_json = state.transport.lock().unwrap().to_json();
            let mtls_compact = state.mtls_state.read().await.to_compact_json();
            let webhooks_status = state
                .webhook_runtime
                .lock()
                .unwrap()
                .as_ref()
                .map(|rt| serde_json::to_value(rt.status()).unwrap_or_else(|_| json!({})))
                .unwrap_or_else(|| {
                    json!({
                        "enabled": false,
                        "bind_addr": "",
                        "port": 0,
                        "total_received": 0,
                        "total_accepted": 0,
                        "total_rejected": 0,
                    })
                });
            let loops_status = state.loop_supervisor.status().await;
            let detected = lattice_adapters::discover_installed_harnesses();
            let installed_names: Vec<String> = detected
                .iter()
                .filter(|h| h.installed)
                .map(|h| h.provider.clone())
                .collect();
            let info_payload = if is_remote_mesh {
                let mut obj = serde_json::Map::new();
                obj.insert("daemon_version".into(), json!(env!("CARGO_PKG_VERSION")));
                obj.insert("git_revision".into(), json!(updater::CURRENT_REVISION));
                obj.insert("protocol_version".into(), json!(PROTOCOL_VERSION));
                obj.insert("storage_schema_version".into(), json!(STORAGE_SCHEMA_VERSION));
                obj.insert("storage_engine".into(), json!(lattice_storage::STORAGE_ENGINE_ID));
                obj.insert("started_at".into(), json!(state.started_at));
                if mesh_policy.adapters_expose {
                    obj.insert("webhooks".into(), webhooks_status);
                }
                if mesh_policy.loops_expose {
                    obj.insert("loops".into(), loops_status);
                }
                if mesh_policy.messaging_expose {
                    obj.insert("unacked_outbox_messages".into(), json!(unacked));
                }
                if mesh_policy.panes_view {
                    obj.insert(
                        "v1_adapters".into(),
                        json!(lattice_core::domain::SUPPORTED_HARNESS_PROVIDERS),
                    );
                    obj.insert("installed_harnesses".into(), json!(installed_names));
                    obj.insert("orchestrator_harness".into(), json!(state.orchestrator.harness()));
                }
                if mesh_policy.memory_expose {
                    obj.insert(
                        "memory_tiers".into(),
                        json!({
                            "hot": hot_count,
                            "cold": cold_count,
                            "hot_to_cold_days": hot_days,
                            "cold_rolloff_days": cold_days,
                        }),
                    );
                    obj.insert(
                        "hotwash".into(),
                        json!({
                            "enabled": hw_en,
                            "active": hw_active,
                            "harness": hw_harness,
                            "model": hw_model,
                        }),
                    );
                }
                if mesh_policy.traces_evals_expose {
                    obj.insert(
                        "traces".into(),
                        json!({
                            "span_count": trace_count,
                            "disk_bytes": trace_bytes,
                            "retention_days": trace_days,
                            "max_retention_days": lattice_storage::MAX_TRACE_RETENTION_DAYS,
                            "otlp_export": otlp_export_snap,
                        }),
                    );
                }
                obj.insert(
                    "mesh_policy".into(),
                    if !mesh_policy.policy_read {
                        json!({
                            "policy_read": false,
                            "redacted": true,
                            "policy_key": "policy_read",
                            "message": "Reading machine policies is disabled for this machine (policy_read=off).",
                        })
                    } else {
                        json!({
                            "local_only_mutation": !mesh_policy.policy_remote_update,
                            "can_remote_update": mesh_policy.policy_remote_update,
                            "policy_read": mesh_policy.policy_read,
                            "enabled_count": mesh_policy.enabled_count(),
                            "total_count": MeshRbacPolicy::total_count(),
                            "policy": mesh_policy,
                        })
                    },
                );
                Value::Object(obj)
            } else {
                json!({
                    "daemon_version": env!("CARGO_PKG_VERSION"),
                    "git_revision": updater::CURRENT_REVISION,
                    "protocol_version": PROTOCOL_VERSION,
                    "storage_schema_version": STORAGE_SCHEMA_VERSION,
                    "storage_engine": lattice_storage::STORAGE_ENGINE_ID,
                    "pid": std::process::id(),
                    "started_at": state.started_at,
                    "runtime_dir": state.runtime_dir.display().to_string(),
                    "pty_socket": state.runtime_dir.join("pty.sock").display().to_string(),
                    "transport": transport_json,
                    "mtls": mtls_compact,
                    "webhooks": webhooks_status,
                    "loops": loops_status,
                    "unacked_outbox_messages": unacked,
                    "v1_adapters": lattice_core::domain::SUPPORTED_HARNESS_PROVIDERS,
                    "installed_harnesses": installed_names,
                    "orchestrator_harness": state.orchestrator.harness(),
                    "memory_tiers": {
                        "hot": hot_count,
                        "cold": cold_count,
                        "hot_to_cold_days": hot_days,
                        "cold_rolloff_days": cold_days,
                    },
                    "hotwash": {
                        "enabled": hw_en,
                        "active": hw_active,
                        "harness": hw_harness,
                        "model": hw_model,
                    },
                    "traces": {
                        "span_count": trace_count,
                        "disk_bytes": trace_bytes,
                        "retention_days": trace_days,
                        "max_retention_days": lattice_storage::MAX_TRACE_RETENTION_DAYS,
                        "otlp_ingest_endpoint": otlp_ingest_ep,
                        "otlp_export": otlp_export_snap,
                    },
                    "optional_modules": {
                        "semantic_memory": sem_mem,
                        "cron_scheduler": cron_en,
                        "hotwash": hw_active,
                        "remote_replication": false,
                        "otlp_export": otlp_export_active
                    },
                    "mesh_policy": {
                        "local_only_mutation": !mesh_policy.policy_remote_update,
                        "can_remote_update": mesh_policy.policy_remote_update,
                        "policy_read": mesh_policy.policy_read,
                        "enabled_count": mesh_policy.enabled_count(),
                        "total_count": MeshRbacPolicy::total_count(),
                        "policy": mesh_policy,
                    }
                })
            };
            jsonrpc_ok(id, info_payload)
        }
        (ClientRole::Control, "tls.status") => {
            let status = state.mtls_state.read().await.to_status_json();
            jsonrpc_ok(id, status)
        }
        (ClientRole::Control, "tls.reload") => {
            let (is_enabled, base_cfg, ctrl_port, pty_port, required) = {
                let guard = state.mtls_state.read().await;
                (
                    guard.enabled,
                    guard.config.clone(),
                    guard.control_tls_port,
                    guard.pty_tls_port,
                    guard.required,
                )
            };
            if !is_enabled {
                return jsonrpc_err(
                    id,
                    ERR_CONFLICT,
                    "mTLS is not enabled on this daemon; restart with --mtls or set mtls_enabled=true",
                    None,
                );
            }
            let loaded = {
                let st = state.store.lock().unwrap();
                let resolved = resolve_effective_mtls_options(&st, &base_cfg);
                load_daemon_mtls_acceptor(&st, &resolved)
            };
            let (new_acceptor, ca_meta, server_meta, eff_tls_dir) = match loaded {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("mTLS reload failed (existing listeners kept active): {e}"),
                        None,
                    );
                }
            };
            let reloaded_at = now_rfc3339();
            let status_json = {
                let mut guard = state.mtls_state.write().await;
                if let Some(ref tx) = guard.control_acceptor_tx {
                    let _ = tx.send(new_acceptor.clone());
                }
                if let Some(ref tx) = guard.pty_acceptor_tx {
                    let _ = tx.send(new_acceptor);
                }
                guard.tls_dir = eff_tls_dir;
                guard.ca_fingerprint_sha256 = Some(ca_meta.fingerprint_sha256.clone());
                guard.server_cert_meta = Some(server_meta.clone());
                guard.last_reloaded_at = Some(reloaded_at);
                guard.to_status_json()
            };
            if let (Some(cp), Some(pp)) = (ctrl_port, pty_port) {
                let disc = build_mtls_discovery_manifest(
                    &state.runtime_dir,
                    required,
                    cp,
                    pp,
                    &ca_meta.fingerprint_sha256,
                    &server_meta,
                );
                if let Err(e) = write_mtls_discovery(&state.runtime_dir, &disc) {
                    return jsonrpc_err(
                        id,
                        -32603,
                        format!("mTLS listeners reloaded, but failed to refresh mtls.json: {e}"),
                        None,
                    );
                }
            }
            let mut out = status_json;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("reloaded".into(), json!(true));
            }
            jsonrpc_ok(id, out)
        }
        (ClientRole::Control, "system.update.status") => {
            let st = state.updater.snapshot();
            let mut val = serde_json::to_value(st).unwrap_or_else(|_| json!({}));
            // Include cached or live LLM-as-Judge fallback alert so Web UI's `(i)` Info popout
            // immediately warns whenever the configured judge model fell back to another model.
            let (judge_snap, unack_flags) = {
                let st_guard = state.store.lock().unwrap();
                let cached = st_guard.eval_judge_status_cached();
                let unack = st_guard.count_unacknowledged_eval_flags();
                drop(st_guard);
                (cached.unwrap_or_else(|| state.eval_runner.judge_status()), unack)
            };
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "eval_judge".to_string(),
                    serde_json::to_value(judge_snap).unwrap_or_else(|_| json!({})),
                );
                obj.insert("eval_unacknowledged_flags".to_string(), json!(unack_flags));
            }
            jsonrpc_ok(id, val)
        }
        (ClientRole::Control, "system.update.check") => {
            // Do not accept caller-supplied repo_dir/target_bin over RPC (prevents git config / binary swap abuse).
            state.updater.set_phase("checking", None);
            let upd = state.updater.clone();
            let res = tokio::task::spawn_blocking(move || {
                let fresh = updater::check_for_update(None, None);
                upd.update_from_check(fresh)
            })
            .await;
            match res {
                Ok(st) => jsonrpc_ok(id, serde_json::to_value(st).unwrap_or_else(|_| json!({}))),
                Err(e) => jsonrpc_err(id, -32603, format!("update check failed: {e}"), None),
            }
        }
        (ClientRole::Control, "system.update.install") => {
            let cur = state.updater.snapshot();
            if matches!(
                cur.phase.as_str(),
                "downloading" | "building" | "verifying" | "installing" | "restarting"
            ) {
                return jsonrpc_ok(
                    id,
                    serde_json::to_value(cur).unwrap_or_else(|_| json!({})),
                );
            }
            let opts = updater::UpgradeOptions {
                force: params
                    .get("force")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                from_source: params
                    .get("from_source")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                allow_dirty: params
                    .get("allow_dirty")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                restart_service: params
                    .get("restart_service")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                repo_dir: None,
                target_bin: None,
                runtime_dir: Some(state.runtime_dir.clone()),
            };
            state.updater.set_phase("checking", None);
            let upd = state.updater.clone();
            tokio::task::spawn_blocking(move || {
                let _ = updater::perform_upgrade(Some(&upd), opts, true);
            });
            let snap = state.updater.snapshot();
            jsonrpc_ok(id, serde_json::to_value(snap).unwrap_or_else(|_| json!({})))
        }
        (ClientRole::Control, "daemon.hot_reload") => {
            if is_remote_mesh {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "daemon.hot_reload is restricted to local control clients",
                    None,
                );
            }
            #[cfg(not(unix))]
            {
                return jsonrpc_err(
                    id,
                    ERR_METHOD_NOT_FOUND,
                    "daemon.hot_reload is only supported on Unix platforms",
                    None,
                );
            }
            #[cfg(unix)]
            {
                let bin_path = match params.get("binary_path").and_then(|v| v.as_str()) {
                    Some(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
                    _ => match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
                            return jsonrpc_err(
                                id,
                                -32603,
                                format!("cannot determine current executable: {e}"),
                                None,
                            );
                        }
                    },
                };
                match fs::symlink_metadata(&bin_path) {
                    Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_file() => {
                        if (meta.permissions().mode() & 0o111) == 0 {
                            return jsonrpc_err(
                                id,
                                ERR_INVALID_PARAMS,
                                format!("binary_path '{}' is not executable", bin_path.display()),
                                None,
                            );
                        }
                    }
                    Ok(_) => {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            format!(
                                "binary_path '{}' must be a regular non-symlink executable file",
                                bin_path.display()
                            ),
                            None,
                        );
                    }
                    Err(e) => {
                        return jsonrpc_err(
                            id,
                            ERR_NOT_FOUND,
                            format!("binary_path '{}' not found: {e}", bin_path.display()),
                            None,
                        );
                    }
                }
                let live_ptys = state.pty.real_pty_seat_ids().len();
                *state.hot_reload_target.lock().unwrap() = Some(bin_path.clone());
                let notify = state.hot_reload_notify.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    notify.notify_one();
                });
                jsonrpc_ok(
                    id,
                    json!({
                        "ok": true,
                        "reloading": true,
                        "pid": std::process::id(),
                        "live_ptys": live_ptys,
                        "binary_path": bin_path.display().to_string(),
                    }),
                )
            }
        }
        (ClientRole::Control, "registry.register") => {
            let Some(yaml_src) = params.get("yaml").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.yaml", None);
            };
            match state.schemas.validate_bundle_yaml(yaml_src) {
                Ok(doc) => {
                    let res = { state.store.lock().unwrap().register_bundle(yaml_src, &doc) };
                    match res {
                        Ok(summary) => jsonrpc_ok(id, serde_json::to_value(summary).unwrap()),
                        Err(StorageError::VersionImmutable(bid, ver)) => jsonrpc_err(
                            id,
                            ERR_VERSION_IMMUTABLE,
                            format!("VERSION_IMMUTABLE: {bid}@{ver}"),
                            None,
                        ),
                        Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
                    }
                }
                Err(e) => jsonrpc_err(
                    id,
                    ERR_BUNDLE_VALIDATION_FAILED,
                    "BUNDLE_VALIDATION_FAILED",
                    Some(json!({ "details": e.to_string() })),
                ),
            }
        }
        (ClientRole::Control, "registry.register_examples") => {
            let mut newly_registered = Vec::new();
            let mut already_present = Vec::new();
            for (_fname, yaml) in EXAMPLE_BUNDLES {
                if let Ok(doc) = state.schemas.validate_bundle_yaml(yaml) {
                    let res = { state.store.lock().unwrap().register_bundle(yaml, &doc) };
                    match res {
                        Ok(s) => newly_registered.push(format!("{}@{}", s.bundle_id, s.version)),
                        Err(StorageError::VersionImmutable(bid, ver)) => {
                            already_present.push(format!("{bid}@{ver}"));
                        }
                        Err(_) => {}
                    }
                }
            }
            jsonrpc_ok(
                id,
                json!({
                    "registered": newly_registered,
                    "already_present": already_present,
                }),
            )
        }
        (ClientRole::Control, "registry.list") => {
            let (res, default_bundle) = {
                let st = state.store.lock().unwrap();
                (st.list_bundles(), st.get_default_bundle().ok().flatten())
            };
            match res {
                Ok(bundles) => {
                    let enriched: Vec<Value> = bundles
                        .into_iter()
                        .map(|b| {
                            let is_def = default_bundle.as_deref() == Some(b.bundle_id.as_str());
                            let mut v = serde_json::to_value(b).unwrap();
                            if let Some(m) = v.as_object_mut() {
                                m.insert("is_default".to_string(), json!(is_def));
                            }
                            v
                        })
                        .collect();
                    jsonrpc_ok(
                        id,
                        json!({
                            "bundles": enriched,
                            "default_bundle": default_bundle,
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "registry.export") => {
            let Some(bid) = params.get("bundle_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.bundle_id", None);
            };
            let ver = params.get("version").and_then(|v| v.as_str());
            let res = { state.store.lock().unwrap().get_bundle_source_yaml(bid, ver) };
            match res {
                Ok((version, yaml)) => jsonrpc_ok(
                    id,
                    json!({ "bundle_id": bid, "version": version, "yaml": yaml }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "registry.delete") => {
            let Some(bid) = params.get("bundle_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.bundle_id", None);
            };
            let ver = params.get("version").and_then(|v| v.as_str());
            let force = params
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = { state.store.lock().unwrap().delete_bundle(bid, ver, force) };
            match res {
                Ok((deleted_bundles, deleted_runs)) => jsonrpc_ok(
                    id,
                    json!({
                        "deleted_bundles": deleted_bundles,
                        "deleted_runs": deleted_runs,
                    }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "registry.clear") => {
            let force = params
                .get("force")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = { state.store.lock().unwrap().clear_all_bundles(force) };
            match res {
                Ok((deleted_bundles, deleted_runs)) => jsonrpc_ok(
                    id,
                    json!({
                        "deleted_bundles": deleted_bundles,
                        "deleted_runs": deleted_runs,
                    }),
                ),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "registry.get_default") => {
            let res = { state.store.lock().unwrap().get_default_bundle() };
            match res {
                Ok(def) => jsonrpc_ok(id, json!({ "default_bundle": def })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "registry.set_default") => {
            let bid = params
                .get("bundle_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let res = { state.store.lock().unwrap().set_default_bundle(bid) };
            match res {
                Ok(def) => jsonrpc_ok(id, json!({ "default_bundle": def })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "registry.get") => {
            let Some(bid) = params.get("bundle_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.bundle_id", None);
            };
            let ver = params.get("version").and_then(|v| v.as_str());
            let res = {
                let st = state.store.lock().unwrap();
                st.get_bundle(bid, ver).map(|(version, doc)| {
                    let source_yaml = st
                        .get_bundle_source_yaml(bid, Some(&version))
                        .ok()
                        .map(|(_, y)| y);
                    (version, doc, source_yaml)
                })
            };
            match res {
                Ok((version, doc, source_yaml)) => jsonrpc_ok(
                    id,
                    json!({
                        "bundle_id": bid,
                        "version": version,
                        "definition": doc,
                        "source_yaml": source_yaml,
                    }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "registry.rename") => {
            let Some(bid) = params.get("bundle_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.bundle_id", None);
            };
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            if name.trim().is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "name cannot be empty", None);
            }
            let ver = params.get("version").and_then(|v| v.as_str());
            let res = { state.store.lock().unwrap().rename_bundle(bid, ver, name) };
            match res {
                Ok(summary) => jsonrpc_ok(id, serde_json::to_value(summary).unwrap()),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "settings.get") => {
            let res = { state.store.lock().unwrap().load_settings() };
            match res {
                Ok(s) => jsonrpc_ok(id, redact_settings_for_rpc(s)),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "endpoint.list") => {
            let res = { state.store.lock().unwrap().list_endpoints() };
            match res {
                Ok(endpoints) => jsonrpc_ok(id, json!({ "endpoints": endpoints })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "endpoint.upsert") => {
            let ep: InferenceEndpoint = match serde_json::from_value(params) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid endpoint payload: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_endpoint(ep) };
            match res {
                Ok(saved) => jsonrpc_ok(id, serde_json::to_value(saved).unwrap()),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "endpoint.delete") => {
            let Some(ep_id) = params.get("id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.id", None);
            };
            let res = { state.store.lock().unwrap().delete_endpoint(ep_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "deleted": deleted, "id": ep_id })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "harness.list") => {
            let (res, endpoints) = {
                let st = state.store.lock().unwrap();
                (st.list_harness_profiles(), st.list_endpoints().unwrap_or_default())
            };
            let detected = lattice_adapters::discover_installed_harnesses();
            match res {
                Ok(profiles) => jsonrpc_ok(
                    id,
                    json!({
                        "harnesses": profiles,
                        "endpoints": endpoints,
                        "detected": detected,
                        "orchestrator_harness": state.orchestrator.harness()
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "harness.detect") => {
            let detected = lattice_adapters::discover_installed_harnesses();
            let installed_count = detected.iter().filter(|h| h.installed).count();
            jsonrpc_ok(
                id,
                json!({
                    "orchestrator_harness": state.orchestrator.harness(),
                    "installed_count": installed_count,
                    "harnesses": detected,
                }),
            )
        }
        (ClientRole::Control, "harness.upsert") => {
            let profile: HarnessProfile = match serde_json::from_value(params) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid harness profile payload: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_harness_profile(profile) };
            match res {
                Ok(saved) => jsonrpc_ok(id, serde_json::to_value(saved).unwrap()),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "harness.delete") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = { state.store.lock().unwrap().delete_harness_profile(name) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "deleted": deleted, "name": name })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "harness.models") => {
            let target_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let resolved = {
                let st = state.store.lock().unwrap();
                let name = target_name.unwrap_or_else(|| {
                    st.load_settings()
                        .ok()
                        .and_then(|s| s["orchestrator_harness"].as_str().map(String::from))
                        .unwrap_or_else(|| "codex".to_string())
                });
                st.resolve_harness(&name)
                    .unwrap_or_else(|_| resolve_harness_profile(&name, &[], &[]))
            };
            let catalog = discover_catalog_for_profile(&resolved);
            jsonrpc_ok(id, serde_json::to_value(catalog).unwrap())
        }
        (ClientRole::Control, "settings.update" | "settings.set") => {
            if let Some(obj) = params.as_object() {
                if obj.keys().any(|k| {
                    k == MESH_POLICY_STORAGE_KEY
                        || k == "mesh_policy"
                        || k.starts_with("mesh_policy.")
                        || k.starts_with("mesh_policy_")
                }) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "Mesh RBAC policies cannot be modified via settings.update; use the local lattice CLI (lattice policy set <feature> on|off).",
                        None,
                    );
                }
            }
            let (prev_harness, prev_model, prev_effort, mut prefs) = {
                let s = state
                    .store
                    .lock()
                    .unwrap()
                    .load_settings()
                    .unwrap_or_else(|_| json!({}));
                (
                    state.orchestrator.harness(),
                    s["orchestrator_model"]
                        .as_str()
                        .unwrap_or("default")
                        .to_string(),
                    s["orchestrator_reasoning_effort"]
                        .as_str()
                        .unwrap_or("default")
                        .to_string(),
                    s["orchestrator_profile_prefs"]
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                )
            };

            let mut patch: serde_json::Map<String, Value> = params
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _)| ALLOWED_SETTINGS_KEYS.contains(&k.as_str()))
                .collect();
            if let Some(sh) = patch.get("seat_default_harness").and_then(|v| v.as_str()) {
                let clean = sh.trim().to_ascii_lowercase();
                if clean.is_empty() || clean == "auto" || clean == "default" {
                    patch.insert("seat_default_harness".to_string(), Value::Null);
                } else if clean != "mock" {
                    let installed: Vec<String> = lattice_adapters::discover_installed_harnesses()
                        .into_iter()
                        .filter(|h| h.installed)
                        .map(|h| h.provider.to_ascii_lowercase())
                        .collect();
                    if !installed.iter().any(|n| n == &clean) {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            format!(
                                "seat_default_harness '{clean}' is not installed on this machine (installed: {})",
                                installed.join(", ")
                            ),
                            Some(json!({ "installed": installed })),
                        );
                    }
                    patch.insert("seat_default_harness".to_string(), json!(clean));
                }
            }
            if let Some(sm) = patch.get("seat_default_model").and_then(|v| v.as_str()) {
                let clean = sm.trim();
                if clean.is_empty() || clean.eq_ignore_ascii_case("default") || clean.eq_ignore_ascii_case("auto") {
                    patch.insert("seat_default_model".to_string(), Value::Null);
                } else {
                    patch.insert("seat_default_model".to_string(), json!(clean));
                }
            }
            if let Some(allowed_val) = patch.get("seat_allowed_harnesses").cloned() {
                if allowed_val.is_null() {
                    // Unrestricted among locally installed harnesses
                } else if let Some(arr) = allowed_val.as_array() {
                    let mut list: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                    list.sort();
                    list.dedup();
                    if list.is_empty() {
                        patch.insert("seat_allowed_harnesses".to_string(), Value::Null);
                    } else {
                        patch.insert("seat_allowed_harnesses".to_string(), json!(list));
                    }
                } else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "seat_allowed_harnesses must be an array of harness names or null",
                        None,
                    );
                }
            }
            if let Some(port_val) = patch.get("otlp_ingest_port").and_then(|v| v.as_u64()) {
                let clamped_port = port_val.clamp(1024, 65535);
                patch.insert("otlp_ingest_port".to_string(), json!(clamped_port));
            }
            if let Some(ep_str) = patch
                .get("otlp_export_endpoint")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let active_ingest_port = trace_bridge::ingest_port_from_bind(
                    state.trace_bridge.ingest_bind().as_deref(),
                );
                if let Err(err) =
                    trace_bridge::validate_otlp_export_endpoint(ep_str, active_ingest_port)
                {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid otlp_export_endpoint URL: {err}"),
                        None,
                    );
                }
            }
            if let Some(max_sp) = patch.get("trace_max_spans").and_then(|v| v.as_u64()) {
                patch.insert("trace_max_spans".to_string(), json!(max_sp.clamp(100, 100_000)));
            }
            let switched_harness = patch
                .get("orchestrator_harness")
                .and_then(|v| v.as_str())
                .map(|h| h != prev_harness)
                .unwrap_or(false);
            let target_harness = patch
                .get("orchestrator_harness")
                .and_then(|v| v.as_str())
                .unwrap_or(&prev_harness)
                .to_string();

            // When switching Orchestrator Harness without explicitly overriding model/effort,
            // restore that profile's saved (model, effort) prefs (or "default") and validate against its catalog!
            if switched_harness {
                if !patch.contains_key("orchestrator_model") {
                    let saved_m = prefs
                        .get(&target_harness)
                        .and_then(|p| p["model"].as_str())
                        .unwrap_or("default")
                        .to_string();
                    patch.insert("orchestrator_model".to_string(), json!(saved_m));
                }
                if !patch.contains_key("orchestrator_reasoning_effort") {
                    let saved_e = prefs
                        .get(&target_harness)
                        .and_then(|p| p["effort"].as_str())
                        .unwrap_or("default")
                        .to_string();
                    patch.insert("orchestrator_reasoning_effort".to_string(), json!(saved_e));
                }
            }

            // Clamp effort against the selected profile + model's supported reasoning levels if model/harness changed
            let resolved_target = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .resolve_harness(&target_harness)
                    .unwrap_or_else(|_| resolve_harness_profile(&target_harness, &[], &[]))
            };
            let cat = discover_catalog_for_profile(&resolved_target);
            let eff_model = patch
                .get("orchestrator_model")
                .and_then(|v| v.as_str())
                .unwrap_or(&prev_model)
                .to_string();
            let eff_effort = patch
                .get("orchestrator_reasoning_effort")
                .and_then(|v| v.as_str())
                .unwrap_or(&prev_effort)
                .to_string();
            let allowed_efforts: Vec<String> = if eff_model == "default" || eff_model.is_empty() {
                cat.default_efforts.clone()
            } else {
                cat.models
                    .iter()
                    .find(|m| m.slug == eff_model)
                    .map(|m| m.efforts.clone())
                    .unwrap_or_else(|| cat.default_efforts.clone())
            };
            let clamped_effort =
                if eff_effort != "default" && !allowed_efforts.iter().any(|e| e == &eff_effort) {
                    patch.insert("orchestrator_reasoning_effort".to_string(), json!("default"));
                    "default".to_string()
                } else {
                    eff_effort
                };

            // Remember (model, effort) per Orchestrator profile so switching back restores your choice cleanly
            if patch.contains_key("orchestrator_model")
                || patch.contains_key("orchestrator_reasoning_effort")
                || switched_harness
            {
                prefs.insert(
                    target_harness.clone(),
                    json!({ "model": eff_model, "effort": clamped_effort }),
                );
                patch.insert(
                    "orchestrator_profile_prefs".to_string(),
                    Value::Object(prefs),
                );
            }

            // Enforce aggressive 7-day max ceiling on trace_retention_days and auto-fill known OTLP export presets
            if let Some(d) = patch.get("trace_retention_days").and_then(|v| v.as_u64()) {
                let clamped = (d as u32).clamp(1, lattice_storage::MAX_TRACE_RETENTION_DAYS);
                patch.insert("trace_retention_days".to_string(), json!(clamped));
            }
            if let Some(preset) = patch
                .get("otlp_export_preset")
                .and_then(|v| v.as_str())
                .map(str::to_ascii_lowercase)
            {
                let empty_ep = patch
                    .get("otlp_export_endpoint")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true);
                if empty_ep {
                    match preset.as_str() {
                        "langfuse" => {
                            patch.insert(
                                "otlp_export_endpoint".to_string(),
                                json!("https://cloud.langfuse.com/api/public/otel/v1/traces"),
                            );
                        }
                        "jaeger" => {
                            patch.insert(
                                "otlp_export_endpoint".to_string(),
                                json!("http://127.0.0.1:4318/v1/traces"),
                            );
                        }
                        "none" => {
                            patch.insert("otlp_export_enabled".to_string(), json!(false));
                        }
                        _ => {}
                    }
                }
            }

            // CRITICAL: release `state.store` mutex BEFORE invoking `orchestrator` (which reads `store`).
            let save_res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .save_settings(&Value::Object(patch))
            };
            match save_res {
                Ok(saved) => {
                    let new_h = saved["orchestrator_harness"]
                        .as_str()
                        .unwrap_or(&prev_harness)
                        .to_string();
                    let new_m = saved["orchestrator_model"]
                        .as_str()
                        .unwrap_or("default")
                        .to_string();
                    let new_e = saved["orchestrator_reasoning_effort"]
                        .as_str()
                        .unwrap_or("default")
                        .to_string();
                    if new_h != prev_harness || new_m != prev_model || new_e != prev_effort {
                        let orch = state.orchestrator.clone();
                        let desired = new_h.clone();
                        // Instant (<1ms) state update + kill old PTY, then spawn replacement off-thread
                        // so rapid Left/Right cycling in Settings never stalls the TUI or Tokio workers.
                        orch.prepare_harness_switch(&desired);
                        tokio::task::spawn_blocking(move || {
                            // Only spawn if user hasn't already switched to an even newer harness.
                            if orch.harness() == desired {
                                let _ = orch.spawn_interactive_pty(120, 34);
                            }
                        });
                    }
                    jsonrpc_ok(id, redact_settings_for_rpc(saved))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "orchestrator.suggest") => {
            let query = params
                .get("request")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let res = { suggest_bundles(&state.store.lock().unwrap(), query) };
            match res {
                Ok(suggestions) => jsonrpc_ok(id, json!({ "suggestions": suggestions })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "orchestrator.status") => {
            jsonrpc_ok(id, state.orchestrator.snapshot())
        }
        (ClientRole::Control, "orchestrator.bootstrap") => {
            let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
            let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(34) as u16;
            if !state.pty.is_alive("orchestrator:main") {
                let orch = state.orchestrator.clone();
                let _ = tokio::task::spawn_blocking(move || orch.spawn_interactive_pty(cols, rows))
                    .await;
            }
            jsonrpc_ok(id, state.orchestrator.snapshot())
        }
        (ClientRole::Control, "orchestrator.restart_pty") => {
            let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
            let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(34) as u16;
            let orch = state.orchestrator.clone();
            match tokio::task::spawn_blocking(move || orch.spawn_interactive_pty(cols, rows)).await
            {
                Ok(Ok(v)) => jsonrpc_ok(id, v),
                Ok(Err(e)) => jsonrpc_err(id, -32603, e, None),
                Err(e) => jsonrpc_err(id, -32603, format!("spawn task failed: {e}"), None),
            }
        }
        (ClientRole::Control, "orchestrator.chat") => {
            let Some(message) = params.get("message").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.message", None);
            };
            let trimmed = message.trim();
            if trimmed.is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "message cannot be empty", None);
            }
            jsonrpc_ok(id, state.orchestrator.send_user_message(trimmed.to_string()))
        }
        (ClientRole::Control, "orchestrator.switch_harness") => {
            let Some(harness) = params.get("harness").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.harness", None);
            };
            let bootstrap = params
                .get("bootstrap")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            // Persist the chosen Orchestrator harness in daemon settings so restarts keep it!
            {
                let st = state.store.lock().unwrap();
                let mut cur = st.load_settings().unwrap_or_else(|_| json!({}));
                if let Some(obj) = cur.as_object_mut() {
                    obj.insert("orchestrator_harness".to_string(), json!(harness));
                    let _ = st.save_settings(&cur);
                }
            }
            let orch = state.orchestrator.clone();
            let h = harness.to_string();
            match tokio::task::spawn_blocking(move || orch.switch_harness(&h, bootstrap)).await {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, -32603, format!("switch task failed: {e}"), None),
            }
        }
        (ClientRole::Control, "bundle.start") => {
            let explicit_bid = params
                .get("bundle_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let (bid, used_default) = match explicit_bid {
                Some(b) => (b, false),
                None => {
                    let def = { state.store.lock().unwrap().get_default_bundle().ok().flatten() };
                    match def {
                        Some(b) => (b, true),
                        None => {
                            return jsonrpc_err(
                                id,
                                ERR_NOT_FOUND,
                                "No bundle_id specified and no default_bundle configured (run `lattice bundle set-default <bundle_id>` or pass a bundle_id).",
                                None,
                            );
                        }
                    }
                }
            };
            let ver = params.get("version").and_then(|v| v.as_str());
            let inputs = params.get("inputs").cloned().unwrap_or_else(|| json!({}));
            let parent_run = params.get("parent_run_id").and_then(|v| v.as_str());
            let parent_step = params.get("parent_step_id").and_then(|v| v.as_str());
            let harness_override = params
                .get("harness_override")
                .and_then(|v| v.as_str())
                .map(String::from);
            let auto_execute = params
                .get("auto_execute")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let start_res = state.concurrent_store.start_bundle_run_concurrent(
                &bid,
                ver,
                &inputs,
                parent_run,
                parent_step,
                harness_override.as_deref(),
            );
            match start_res {
                Ok((run_id, pinned_version)) => {
                    if auto_execute {
                        state.engine.spawn_run(run_id.clone(), harness_override);
                    }
                    jsonrpc_ok(
                        id,
                        json!({
                            "run_id": run_id,
                            "bundle_id": bid,
                            "pinned_version": pinned_version,
                            "used_default_bundle": used_default,
                            "auto_executed": auto_execute
                        }),
                    )
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "bundle.list") => {
            let limit = params.get("limit").and_then(|v| v.as_i64()).unwrap_or(50).clamp(1, 500);
            let res = { state.store.lock().unwrap().list_runs(limit) };
            match res {
                Ok(mut runs) => {
                    // Enrich each task with its live active tool icon/label for the Graph left sidebar
                    for r in &mut runs {
                        if let Some(tasks) = r.get_mut("tasks").and_then(|v| v.as_array_mut()) {
                            for task in tasks {
                                if let Some(sid) = task["seat_id"].as_str()
                                    && let Some(act) = state.activity.get(sid)
                                {
                                    let icon = match act.tool_kind.as_str() {
                                        "bash" | "shell" | "exec" => "⚙",
                                        "edit" | "write" | "patch" => "✎",
                                        "read" | "view" | "inspect" => "◎",
                                        "search" | "grep" | "glob" => "⚡",
                                        "delegate" | "mailbox" => "◈",
                                        "think" | "plan" => "∿",
                                        _ => "✦",
                                    };
                                    task["active_tool_icon"] = json!(icon);
                                    task["active_tool"] = json!(act.tool_kind);
                                }
                            }
                        }
                    }
                    jsonrpc_ok(id, json!({ "runs": runs }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "bundle.get") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            let res = { state.store.lock().unwrap().get_run_summary(run_id) };
            match res {
                Ok(v) => jsonrpc_ok(id, v),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "bundle.graph.get") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            match state.engine.get_live_bundle_graph(run_id) {
                Ok(graph) => jsonrpc_ok(id, serde_json::to_value(graph).unwrap()),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "seat.activity") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            let current = state.activity.get(seat_id);
            let recent = state.activity.recent_for_seat(seat_id);
            jsonrpc_ok(id, json!({ "seat_id": seat_id, "current": current, "recent": recent }))
        }
        (ClientRole::Control, "bundle.cancel") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            match state.engine.cancel_run(run_id) {
                Ok(cancelled_runs) => {
                    for rid in &cancelled_runs {
                        pause_loops_for_run(state, rid);
                    }
                    jsonrpc_ok(id, json!({ "cancelled_runs": cancelled_runs }))
                }
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "bundle.delete") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            pause_loops_for_run(state, run_id);
            match state.engine.delete_run(run_id) {
                Ok(deleted_runs) => {
                    for rid in &deleted_runs {
                        pause_loops_for_run(state, rid);
                    }
                    jsonrpc_ok(id, json!({ "deleted_runs": deleted_runs }))
                }
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "bundle.finish_step") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            let step_id = params.get("step_id").and_then(|v| v.as_str());
            let note = params
                .get("note")
                .and_then(|v| v.as_str())
                .map(String::from);
            match state
                .engine
                .finish_interactive_step(run_id, step_id, note, None)
            {
                Ok(v) => jsonrpc_ok(id, v),
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.spawn") => {
            let role_name = params
                .get("role")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("worker")
                .to_string();
            let prompt = params
                .get("prompt")
                .or_else(|| params.get("task"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let parent_seat = params
                .get("parent_seat")
                .or_else(|| params.get("from_seat"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let harness = params
                .get("harness")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let model = params
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            // Enforce local-machine installed harnesses + configured Seat Agent defaults/allowlist
            let local_settings = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .load_settings()
                    .unwrap_or_else(|_| json!({}))
            };
            let installed_harnesses: Vec<String> = lattice_adapters::discover_installed_harnesses()
                .into_iter()
                .filter(|h| h.installed)
                .map(|h| h.provider.to_ascii_lowercase())
                .collect();
            let allowed_harnesses: Vec<String> = local_settings
                .get("seat_allowed_harnesses")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_ascii_lowercase()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let effective_pool: Vec<String> = if allowed_harnesses.is_empty() {
                installed_harnesses.clone()
            } else {
                installed_harnesses
                    .iter()
                    .filter(|h| allowed_harnesses.iter().any(|a| a == *h))
                    .cloned()
                    .collect()
            };
            let cfg_default_harness = local_settings
                .get("seat_default_harness")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty() && s != "auto" && s != "default");
            let cfg_default_model = local_settings
                .get("seat_default_model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default") && !s.eq_ignore_ascii_case("auto"))
                .map(String::from);

            let harness = match harness {
                Some(req_h) => {
                    let h_norm = req_h.trim().to_ascii_lowercase();
                    if h_norm != "mock" {
                        if !installed_harnesses.iter().any(|n| n == &h_norm) {
                            return jsonrpc_err(
                                id,
                                ERR_INVALID_PARAMS,
                                format!(
                                    "harness '{req_h}' is not installed on this local machine (installed: {})",
                                    installed_harnesses.join(", ")
                                ),
                                Some(json!({
                                    "requested": req_h,
                                    "installed": installed_harnesses,
                                    "allowed": effective_pool,
                                })),
                            );
                        }
                        if !allowed_harnesses.is_empty()
                            && !allowed_harnesses.iter().any(|n| n == &h_norm)
                        {
                            return jsonrpc_err(
                                id,
                                ERR_INVALID_PARAMS,
                                format!(
                                    "harness '{req_h}' is disabled for Seat Agents on this machine (allowed: {})",
                                    effective_pool.join(", ")
                                ),
                                Some(json!({
                                    "requested": req_h,
                                    "installed": installed_harnesses,
                                    "allowed": effective_pool,
                                })),
                            );
                        }
                    }
                    Some(h_norm)
                }
                None => {
                    let picked = cfg_default_harness
                        .filter(|d| effective_pool.iter().any(|p| p == d))
                        .or_else(|| effective_pool.first().cloned())
                        .or_else(|| {
                            let oh = state.orchestrator.harness().to_ascii_lowercase();
                            installed_harnesses.iter().any(|n| n == &oh).then_some(oh)
                        })
                        .or_else(|| installed_harnesses.first().cloned());
                    if picked.is_none() {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            "no supported coding harness is installed on this local machine for Seat Agents",
                            Some(json!({ "installed": installed_harnesses })),
                        );
                    }
                    picked
                }
            };
            let model = model.or(cfg_default_model);
            let reasoning_effort = params
                .get("reasoning_effort")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            // Default cwd to parent pane's cwd when available
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| {
                    let ps = parent_seat.as_deref()?;
                    let doc = session::load_arc(&state.data_dir);
                    doc.workspaces.iter().find_map(|w| {
                        w.tabs.iter().find_map(|t| {
                            t.panes.iter().find_map(|p| {
                                p.seat_id.eq_ignore_ascii_case(ps).then(|| {
                                    if !p.cwd.trim().is_empty() {
                                        p.cwd.clone()
                                    } else {
                                        w.cwd.clone()
                                    }
                                })
                            })
                        })
                    })
                });
            let workspace_mode = params
                .get("workspace_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("shared")
                .to_string();
            let timeout_secs = params
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(600);
            let wait = params
                .get("wait")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let notify_parent = params
                .get("notify_parent")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let cb: Option<std::sync::Arc<dyn Fn(lattice_runtime::ControllerSeatRecord) + Send + Sync>> =
                if notify_parent && parent_seat.is_some() {
                    let st_clone = state.clone();
                    Some(std::sync::Arc::new(move |rec: lattice_runtime::ControllerSeatRecord| {
                        let Some(ref target_parent) = rec.parent_seat else {
                            return;
                        };
                        let body = if rec.status == "completed" {
                            let res_txt = rec.result_text.as_deref().unwrap_or("(no output)");
                            format!(
                                "[Seat Agent `{}` (`{}`) completed in {}ms]\n\n{}",
                                rec.role,
                                rec.seat_id,
                                rec.latency_ms.unwrap_or(0),
                                res_txt
                            )
                        } else {
                            format!(
                                "[Seat Agent `{}` (`{}`) ended with status `{}`: {}]",
                                rec.role,
                                rec.seat_id,
                                rec.status,
                                rec.error.as_deref().unwrap_or("unknown error")
                            )
                        };
                        let lane_str = format!("seat:{}", rec.role);
                        let subject_str = format!("Seat `{}` {}", rec.role, rec.status);
                        let payload = json!({
                            "text": body,
                            "subject": subject_str,
                            "kind": "seat_result",
                            "seat_id": rec.seat_id,
                            "run_id": rec.run_id,
                            "role": rec.role,
                            "status": rec.status,
                            "latency_ms": rec.latency_ms,
                            "_lane": lane_str,
                            "_delivery_mode": "mailbox",
                            "_no_reply_needed": true,
                            "_reply_to_seat": rec.seat_id,
                        });
                        let input = AgentMessageEnqueueInput {
                            from_seat: rec.seat_id.clone(),
                            to_machine: None,
                            to_target: target_parent.clone(),
                            correlation_id: Some(rec.run_id.clone()),
                            reply_to: Some(rec.seat_id.clone()),
                            subject: Some(subject_str),
                            priority: Some(10),
                            max_attempts: Some(3),
                            deliver_when_idle: false,
                            wake_agent: true,
                            delay_ms: None,
                            ttl_ms: Some(86_400_000),
                            idempotency_key: Some(format!("seat_done:{}", rec.seat_id)),
                            text: body,
                            payload,
                        };
                        if let Ok((msg, dedup)) = st_clone
                            .concurrent_store
                            .enqueue_agent_message_concurrent(&input, false)
                            && !dedup
                        {
                            if let Ok(mut counts) = st_clone.pending_msg_counts.write() {
                                let slug = lattice_storage::canonical_seat_slug(&msg.to_target);
                                *counts.entry(slug).or_insert(0) += 1;
                            }
                            let _ = st_clone.mailbox_hub.notify_seat(&msg.to_target);
                            st_clone.loop_supervisor.notify_queue_activity();
                        }
                    }))
                } else {
                    None
                };

            let req = lattice_runtime::ControllerSeatRequest {
                role: role_name,
                prompt,
                parent_seat,
                harness,
                model,
                reasoning_effort,
                cwd,
                workspace_mode,
                timeout_secs,
                wait,
                notify_parent,
            };
            match state.engine.spawn_controller_seat(req, cb).await {
                Ok(mut v) => {
                    if !wait
                        && let Some(obj) = v.as_object_mut()
                        && let Some(sid) = obj.get("seat_id").and_then(|x| x.as_str()).map(String::from)
                    {
                        obj.insert(
                            "wait_cmd".to_string(),
                            json!(format!("lattice seat wait {sid} --timeout-ms 600000 --json")),
                        );
                        obj.insert(
                            "next_step".to_string(),
                            json!("DO NOT use schedule/timers or sleep polling. Wait with instant <10ms event-driven wakeup by running wait_cmd (or passing multiple seat IDs to `lattice seat wait`)."),
                        );
                    }
                    jsonrpc_ok(id, v)
                }
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.status") => {
            let target = params
                .get("seat_id")
                .or_else(|| params.get("target"))
                .or_else(|| params.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target.trim().is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            }
            if let Some(v) = state.engine.get_controller_seat_status(target) {
                return jsonrpc_ok(id, v);
            }
            let res = { state.store.lock().unwrap().get_seat(target) };
            match res {
                Ok(mut seat) => {
                    let sid = seat["seat_id"].as_str().unwrap_or(target).to_string();
                    let pty_alive = state.pty.is_alive(&sid);
                    let active = state.engine.is_seat_active(&sid);
                    if let Some(obj) = seat.as_object_mut() {
                        obj.insert("kind".to_string(), json!("seat"));
                        obj.insert("pty_alive".to_string(), json!(pty_alive));
                        obj.insert("active".to_string(), json!(active));
                        let stored_status = obj
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if !active
                            && !pty_alive
                            && matches!(stored_status.as_str(), "running" | "active" | "starting")
                        {
                            obj.insert("status".to_string(), json!("interrupted"));
                            obj.entry("error".to_string()).or_insert_with(|| {
                                json!("seat process is no longer alive (daemon restarted or process exited)")
                            });
                            if let Ok(mut st) = state.store.lock() {
                                let _ = st.update_seat_state(&sid, "interrupted", None, None);
                            }
                        }
                    }
                    jsonrpc_ok(id, seat)
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.wait") => {
            let mut ids: Vec<String> = Vec::new();
            if let Some(one) = params
                .get("seat_id")
                .or_else(|| params.get("target"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.push(one.to_string());
            }
            if let Some(arr) = params.get("seat_ids").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                        && !ids.iter().any(|x| x == s)
                    {
                        ids.push(s.to_string());
                    }
                }
            }
            if ids.is_empty() {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "seat.wait requires `seat_id` or non-empty `seat_ids`",
                    None,
                );
            }
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(120_000);
            let wait_all = params
                .get("wait_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res = state
                .engine
                .wait_controller_seats(&ids, timeout_ms, wait_all)
                .await;
            jsonrpc_ok(id, res)
        }
        (ClientRole::Control, "seat.read") => {
            let target = params
                .get("seat_id")
                .or_else(|| params.get("target"))
                .or_else(|| params.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target.trim().is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            }
            let lines = params
                .get("lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(120) as usize;
            match state.engine.read_controller_seat(target, lines) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => {
                    // Fallback to persisted Fjall seat + transcripts (e.g. after a daemon restart)
                    let persisted = {
                        let mut st = state.store.lock().unwrap();
                        match st.get_seat(target) {
                            Ok(seat) => {
                                let sid = seat["seat_id"].as_str().unwrap_or(target).to_string();
                                let pty_alive = state.pty.is_alive(&sid);
                                let active = state.engine.is_seat_active(&sid);
                                let stored_status = seat["status"]
                                    .as_str()
                                    .unwrap_or("unknown")
                                    .to_string();
                                let effective_status = if !active
                                    && !pty_alive
                                    && matches!(
                                        stored_status.to_ascii_lowercase().as_str(),
                                        "running" | "active" | "starting"
                                    ) {
                                    let _ = st.update_seat_state(&sid, "interrupted", None, None);
                                    "interrupted".to_string()
                                } else {
                                    stored_status
                                };
                                let transcripts =
                                    st.list_seat_transcripts(&sid).unwrap_or_default();
                                let last_result = transcripts
                                    .iter()
                                    .rev()
                                    .find_map(|t| t["body"].as_str().map(String::from));
                                Some(json!({
                                    "ok": true,
                                    "kind": "seat",
                                    "seat_id": sid,
                                    "role": seat["role"],
                                    "status": effective_status,
                                    "active": active,
                                    "pty_alive": pty_alive,
                                    "result": last_result,
                                    "error": if effective_status == "interrupted" {
                                        json!("seat process is no longer alive (daemon restarted or process exited)")
                                    } else {
                                        Value::Null
                                    },
                                    "live_lines": [],
                                    "transcript_count": transcripts.len(),
                                    "transcripts": transcripts,
                                }))
                            }
                            Err(_) => None,
                        }
                    };
                    match persisted {
                        Some(v) => jsonrpc_ok(id, v),
                        None => jsonrpc_err(id, ERR_NOT_FOUND, e.to_string(), None),
                    }
                }
            }
        }
        (ClientRole::Control, "seat.stop") => {
            let target = params
                .get("seat_id")
                .or_else(|| params.get("target"))
                .or_else(|| params.get("role"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target.trim().is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            }
            let reason = params
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("stopped by controller");
            match state.engine.stop_controller_seat(target, reason) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.list") => {
            let run_id_opt = params
                .get("run_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let parent_seat = params
                .get("parent_seat")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let include_inactive = params
                .get("include_inactive")
                .or_else(|| params.get("all"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let Some(run_id) = run_id_opt else {
                // No run_id specified: return ALL active (or historical) controller-spawned seats
                // plus any live orchestrator bundle seats!
                let mut seats = state
                    .engine
                    .list_controller_seats(parent_seat, include_inactive);
                let mut seen: std::collections::HashSet<String> = seats
                    .iter()
                    .filter_map(|v| v["seat_id"].as_str().map(String::from))
                    .collect();
                if parent_seat.is_none() {
                    for active in state.engine.active_seats_snapshot() {
                        if seen.insert(active.seat_id.clone()) {
                            seats.push(json!({
                                "kind": "seat",
                                "seat_id": active.seat_id,
                                "run_id": active.run_id,
                                "role": active.role,
                                "parent_seat": active.parent_seat,
                                "harness": active.harness,
                                "current_harness": active.harness,
                                "status": active.status,
                                "worktree_path": active.worktree_path,
                                "started_at_ms": active.started_at_ms,
                                "active": true,
                                "pty_alive": state.pty.is_alive(&active.seat_id),
                            }));
                        }
                    }
                }
                let total = seats.len();
                return jsonrpc_ok(
                    id,
                    json!({
                        "ok": true,
                        "seats": seats,
                        "count": total,
                    }),
                );
            };
            let res = { state.store.lock().unwrap().list_seats(run_id) };
            match res {
                Ok(mut seats) => {
                    let default_h = lattice_adapters::default_installed_orchestrator_harness();
                    let installed_hs: Vec<String> = lattice_adapters::discover_installed_harnesses()
                        .into_iter()
                        .filter(|h| h.installed)
                        .map(|h| h.provider)
                        .collect();
                    if !include_inactive {
                        seats.retain(|seat| {
                            let sid = seat["seat_id"].as_str().unwrap_or("");
                            let status = seat["status"].as_str().unwrap_or("").to_ascii_lowercase();
                            if matches!(
                                status.as_str(),
                                "completed" | "failed" | "crashed" | "cancelled" | "exited" | "shutdown"
                            ) {
                                return false;
                            }
                            if status == "idle"
                                && !state.engine.is_seat_active(sid)
                                && !state.pty.is_alive(sid)
                            {
                                return false;
                            }
                            true
                        });
                    }
                    for seat in &mut seats {
                        let sid = seat["seat_id"].as_str().unwrap_or("").to_string();
                        if let Some(obj) = seat.as_object_mut() {
                            obj.insert("pty_alive".to_string(), json!(state.pty.is_alive(&sid)));
                            obj.insert("active".to_string(), json!(state.engine.is_seat_active(&sid)));
                            let cur_h = obj
                                .get("current_harness")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .unwrap_or("");
                            if cur_h.is_empty()
                                || (cur_h.eq_ignore_ascii_case("codex")
                                    && !installed_hs.is_empty()
                                    && !installed_hs.iter().any(|h| h.eq_ignore_ascii_case("codex")))
                            {
                                obj.insert("current_harness".to_string(), json!(default_h));
                            }
                        }
                    }
                    jsonrpc_ok(id, json!({ "seats": seats }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.get") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            let res = { state.store.lock().unwrap().get_seat(seat_id) };
            match res {
                Ok(seat) => jsonrpc_ok(id, seat),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control | ClientRole::Adapter { .. }, "seat.transcript.list") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
                && auth_sid != seat_id
            {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: adapters may only read transcripts for their own seat_id",
                    None,
                );
            }
            let res = { state.store.lock().unwrap().list_seat_transcripts(seat_id) };
            match res {
                Ok(entries) => jsonrpc_ok(id, json!({ "entries": entries })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.transcript.query") => {
            let Some(query) = params.get("query").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.query", None);
            };
            let run_id = params.get("run_id").and_then(|v| v.as_str());
            let res = { state.store.lock().unwrap().search_transcripts(query, run_id) };
            match res {
                Ok(hits) => jsonrpc_ok(id, json!({ "hits": hits })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.swap_harness") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            let Some(new_harness) = params.get("to_harness").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.to_harness", None);
            };
            let max_turns = params
                .get("max_turns")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let max_chars = params
                .get("max_chars")
                .and_then(|v| v.as_u64())
                .unwrap_or(16384) as usize;
            match state
                .engine
                .swap_seat_harness(seat_id, new_harness, max_turns, max_chars)
            {
                Ok(res) => jsonrpc_ok(id, res),
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "seat.open_live_tui") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(110) as u16;
            let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(32) as u16;
            let force = params.get("force").and_then(|v| v.as_bool()).unwrap_or(true);
            if !force && state.pty.has_real_pty(seat_id) {
                return jsonrpc_ok(
                    id,
                    json!({
                        "seat_id": seat_id,
                        "pid": state.pty.pid(seat_id),
                        "already_alive": true,
                        "live_tui": true,
                    }),
                );
            }
            let (harness, run_id_owned, native_sid, cwd, resolved, is_coordinator) = {
                let st = state.store.lock().unwrap();
                let seat = match st.get_seat(seat_id) {
                    Ok(s) => s,
                    Err(StorageError::NotFound(m)) => return jsonrpc_err(id, ERR_NOT_FOUND, m, None),
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                };
                let run_id = seat["run_id"].as_str().unwrap_or("").to_string();
                let role_name = seat["role"].as_str().unwrap_or("");
                let is_coord = role_name == "coordinator";
                let mut role_harness: Option<String> = None;
                let mut role_model: Option<String> = None;
                let mut role_effort: Option<String> = None;
                let mut run_repo: Option<PathBuf> = None;
                if let Ok(summary) = st.get_run_summary(&run_id) {
                    run_repo = summary["inputs"]["repo"]
                        .as_str()
                        .map(PathBuf::from)
                        .filter(|p| p.exists());
                    let bid = summary["bundle_id"].as_str().unwrap_or("");
                    let ver = summary["bundle_version"].as_str();
                    if let Ok((_, doc)) = st.get_bundle(bid, ver) {
                        if is_coord {
                            let settings = st.load_settings().unwrap_or_else(|_| json!({}));
                            role_harness = doc["escalation_policy"]["coordinator"]["harness"]
                                .as_str()
                                .map(String::from)
                                .or_else(|| {
                                    settings["orchestrator_harness"]
                                        .as_str()
                                        .map(String::from)
                                });
                            role_model = doc["escalation_policy"]["coordinator"]["model"]
                                .as_str()
                                .map(String::from)
                                .or_else(|| {
                                    settings["orchestrator_model"]
                                        .as_str()
                                        .filter(|m| !m.is_empty() && *m != "default")
                                        .map(String::from)
                                });
                            role_effort = settings["orchestrator_reasoning_effort"]
                                .as_str()
                                .filter(|e| !e.is_empty() && *e != "default")
                                .map(String::from);
                        } else if let Some(rdef) = doc["roles"].get(role_name) {
                            role_harness = rdef["harness"].as_str().map(String::from);
                            role_model = rdef["model"]
                                .as_str()
                                .filter(|m| !m.is_empty() && *m != "default")
                                .map(String::from);
                            role_effort = rdef["reasoning_effort"]
                                .as_str()
                                .filter(|e| !e.is_empty() && *e != "default")
                                .map(String::from);
                        }
                    }
                }
                let mut h = seat["current_harness"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .or(role_harness)
                    .unwrap_or_else(lattice_adapters::default_installed_orchestrator_harness);
                if h != "mock" && !lattice_adapters::discover_installed_harnesses().iter().any(|d| d.provider == h && d.installed) {
                    h = lattice_adapters::default_installed_orchestrator_harness();
                    role_model = None;
                }
                if is_coord {
                    let settings = st.load_settings().unwrap_or_else(|_| json!({}));
                    if settings["orchestrator_harness"].as_str() != Some(h.as_str()) {
                        // Never leak a different harness's saved orchestrator_model (e.g. Codex model)
                        // into an opencode/claude coordinator seat!
                        role_model = None;
                    }
                }
                let cwd = seat["worktree_path"]
                    .as_str()
                    .map(PathBuf::from)
                    .filter(|p| p.exists())
                    .or(run_repo)
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
                let sid = st.get_latest_native_session(seat_id).ok().flatten();
                let mut res = st
                    .resolve_harness(&h)
                    .unwrap_or_else(|_| resolve_harness_profile(&h, &[], &[]));
                if let Some(m) = role_model {
                    res.model = Some(m);
                }
                if let Some(e) = role_effort {
                    res.reasoning_effort = Some(e);
                }
                (h, run_id, sid, cwd, res, is_coord)
            };
            let coord_brief = if is_coordinator && !run_id_owned.is_empty() {
                Some(state.engine.build_coordinator_brief(&run_id_owned))
            } else {
                None
            };
            state.pty.kill(seat_id);
            let pty_cmd = match build_interactive_pty_command(
                &resolved,
                &cwd,
                coord_brief.as_deref(),
                native_sid.as_deref(),
                is_coordinator,
                Some(&state.runtime_dir),
            ) {
                Ok(c) => c,
                Err(e) => return jsonrpc_err(id, -32603, e, None),
            };
            let mut env_map = HashMap::from([(
                "SHELL".to_string(),
                lattice_core::default_shell_path().to_string(),
            )]);
            if is_coordinator {
                env_map.insert("LATTICE_ENV".to_string(), "1".to_string());
                env_map.insert("LATTICE_ROLE".to_string(), "coordinator".to_string());
                env_map.insert(
                    "LATTICE_RUNTIME_DIR".to_string(),
                    state.runtime_dir.display().to_string(),
                );
                if let Ok(exe) = std::env::current_exe()
                    && let Some(dir) = exe.parent()
                {
                    let cur = std::env::var_os("PATH");
                    let new_path = lattice_core::platform::prepend_to_path_env(
                        &[dir.to_path_buf()],
                        cur.as_deref(),
                    );
                    env_map.insert("PATH".to_string(), new_path.to_string_lossy().into_owned());
                }
            }
            for (k, v) in pty_cmd.env_set {
                env_map.insert(k, v);
            }
            env_map.insert("LATTICE_SEAT_ID".to_string(), seat_id.to_string());
            env_map.insert(
                "LATTICE_RUNTIME_DIR".to_string(),
                state.runtime_dir.display().to_string(),
            );
            let pty = state.pty.clone();
            let spec = PtySpawnSpec {
                seat_id: seat_id.to_string(),
                program: pty_cmd.program,
                args: pty_cmd.args,
                cwd,
                cols: cols.max(40),
                rows: rows.max(12),
                env: env_map,
                env_remove: pty_cmd.env_remove,
                sandbox: None,
            };
            match tokio::task::spawn_blocking(move || pty.spawn(spec)).await {
                Ok(Ok(pid)) => jsonrpc_ok(
                    id,
                    json!({
                        "seat_id": seat_id,
                        "harness": harness,
                        "provider": resolved.provider,
                        "auth_mode": resolved.auth_mode,
                        "pid": pid,
                        "live_tui": true
                    }),
                ),
                Ok(Err(e)) => jsonrpc_err(id, -32603, e.to_string(), None),
                Err(e) => jsonrpc_err(id, -32603, format!("spawn task failed: {e}"), None),
            }
        }
        (ClientRole::Control, "seat.spawn_shell") => {
            let Some(seat_id) = params.get("seat_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
            };
            let cwd = params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .or_else(|| {
                    let s = { state.store.lock().unwrap().get_seat(seat_id).ok() };
                    s.and_then(|v| v["worktree_path"].as_str().map(PathBuf::from))
                })
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let program = params
                .get("program")
                .and_then(|v| v.as_str())
                .unwrap_or("sh")
                .to_string();
            let args: Vec<String> = params
                .get("args")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let mut shell_env = HashMap::new();
            shell_env.insert("LATTICE_SEAT_ID".to_string(), seat_id.to_string());
            shell_env.insert(
                "LATTICE_RUNTIME_DIR".to_string(),
                state.runtime_dir.display().to_string(),
            );
            let pty = state.pty.clone();
            let spec = PtySpawnSpec {
                seat_id: seat_id.to_string(),
                program,
                args,
                cwd,
                cols: 100,
                rows: 30,
                env: shell_env,
                env_remove: Vec::new(),
                sandbox: None,
            };
            match tokio::task::spawn_blocking(move || pty.spawn(spec)).await {
                Ok(Ok(pid)) => jsonrpc_ok(id, json!({ "seat_id": seat_id, "pid": pid, "attached_ready": true })),
                Ok(Err(e)) => jsonrpc_err(id, -32603, e.to_string(), None),
                Err(e) => jsonrpc_err(id, -32603, format!("spawn task failed: {e}"), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "artifact.list") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            if !is_valid_safe_run_id(run_id) {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "invalid run_id", None);
            }
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let allowed_run = {
                    let st = state.store.lock().unwrap();
                    adapter_seat_run_id(&st, auth_sid)
                };
                if allowed_run.as_deref() != Some(run_id) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters may only list artifacts for their own run",
                        None,
                    );
                }
            }
            let res = { state.store.lock().unwrap().list_artifacts(run_id) };
            match res {
                Ok(artifacts) => jsonrpc_ok(id, json!({ "artifacts": artifacts })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "artifact.read") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            if !is_valid_safe_run_id(run_id) {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "invalid run_id", None);
            }
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\')
                || name.contains("..")
                || name.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "invalid artifact name", None);
            }
            let data_dir = {
                let st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                    && adapter_seat_run_id(&st, auth_sid).as_deref() != Some(run_id)
                {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters may only read artifacts for their own run",
                        None,
                    );
                }
                st.data_dir().to_path_buf()
            };
            let artifacts_dir = data_dir.join("runs").join(run_id).join("artifacts");
            let path = artifacts_dir.join(name);
            let Ok(canon_dir) = fs::canonicalize(&artifacts_dir) else {
                return jsonrpc_err(id, ERR_NOT_FOUND, format!("artifact '{name}' not found"), None);
            };
            let Ok(canon_file) = fs::canonicalize(&path) else {
                return jsonrpc_err(id, ERR_NOT_FOUND, format!("artifact '{name}' not found"), None);
            };
            if !canon_file.starts_with(&canon_dir) {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "artifact path escapes run directory", None);
            }
            match fs::read_to_string(&canon_file) {
                Ok(content) => jsonrpc_ok(id, json!({ "run_id": run_id, "name": name, "content": content })),
                Err(_) => jsonrpc_err(id, ERR_NOT_FOUND, format!("artifact '{name}' not found"), None),
            }
        }
        (ClientRole::Control, "escalation.list") => {
            let status = params.get("status").and_then(|v| v.as_str());
            match state
                .store
                .lock()
                .unwrap()
                .list_records(Some("escalation"), status)
            {
                Ok(escalations) => jsonrpc_ok(id, json!({ "escalations": escalations })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "escalation.respond") => {
            let Some(record_id) = params.get("record_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.record_id", None);
            };
            let Some(answer) = params.get("answer").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.answer", None);
            };
            let harness_override = params
                .get("harness_override")
                .and_then(|v| v.as_str())
                .map(String::from);
            match state
                .engine
                .respond_to_escalation(record_id, answer, harness_override)
            {
                Ok(rec) => jsonrpc_ok(id, rec),
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "approval.list") => {
            let status = params.get("status").and_then(|v| v.as_str());
            match state
                .store
                .lock()
                .unwrap()
                .list_records(Some("approval"), status)
            {
                Ok(approvals) => jsonrpc_ok(id, json!({ "approvals": approvals })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "approval.resolve") => {
            let Some(record_id) = params.get("record_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.record_id", None);
            };
            let decision = params
                .get("decision")
                .and_then(|v| v.as_str())
                .unwrap_or("approved");
            let status = if decision == "rejected" || decision == "deny" {
                "rejected"
            } else {
                "resolved"
            };
            let note = params.get("note").and_then(|v| v.as_str()).unwrap_or("");
            let res = {
                state.store.lock().unwrap().resolve_record(
                    record_id,
                    status,
                    &json!({ "decision": decision, "note": note }),
                )
            };
            match res {
                Ok(rec) => jsonrpc_ok(id, rec),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control | ClientRole::Adapter { .. }, "approval.create") => {
            let title = params
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Bundle Improvement Proposal")
                .trim();
            let bundle_id = params
                .get("bundle_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rationale = params
                .get("rationale")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let suggestion = params
                .get("suggestion")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let candidate_yaml = params.get("candidate_yaml").and_then(|v| v.as_str());

            // SEC-03: if candidate_yaml is attached, fail closed unless base bundle exists & passes guardrails!
            let mut guardrail_report: Option<Value> = None;
            if let Some(cand_yaml) = candidate_yaml {
                let Some(bid) = bundle_id else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "approval.create with candidate_yaml requires params.bundle_id",
                        None,
                    );
                };
                let base_doc = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .get_bundle(bid, None)
                        .ok()
                        .map(|(_yaml, def)| def)
                };
                let Some(base) = base_doc else {
                    return jsonrpc_err(
                        id,
                        ERR_NOT_FOUND,
                        format!("base bundle '{bid}' not found for SEC-03 guardrail check"),
                        None,
                    );
                };
                match state.schemas.validate_bundle_yaml(cand_yaml) {
                    Ok(cand_doc) => {
                        let rep = verify_bundle_mutation_guardrails(&base, &cand_doc, 5, 10);
                        if rep.decision == GuardrailDecision::Tier3HardBlocked {
                            return jsonrpc_err(
                                id,
                                ERR_CONFLICT,
                                format!(
                                    "SEC-03_GUARDRAIL_BLOCKED: {}",
                                    rep.reasons.join("; ")
                                ),
                                None,
                            );
                        }
                        guardrail_report = serde_json::to_value(rep).ok();
                    }
                    Err(e) => {
                        return jsonrpc_err(
                            id,
                            ERR_BUNDLE_VALIDATION_FAILED,
                            format!("candidate_yaml invalid: {e}"),
                            None,
                        );
                    }
                }
            }

            let explicit_run_id = params
                .get("run_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let seat_id_opt = match &*role {
                ClientRole::Adapter { seat_id, .. } => Some(seat_id.clone()),
                _ => params.get("seat_id").and_then(|v| v.as_str()).map(String::from),
            };
            let resolved_run_id = if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let own_run = {
                    let st = state.store.lock().unwrap();
                    adapter_seat_run_id(&st, auth_sid)
                };
                if let Some(ref exp) = explicit_run_id
                    && own_run.as_deref() != Some(exp.as_str())
                {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters may only create approvals for their own run",
                        None,
                    );
                }
                own_run
            } else {
                explicit_run_id
                    .or_else(|| {
                        seat_id_opt
                            .as_deref()
                            .and_then(|s| s.split(':').next())
                            .filter(|s| s.starts_with("run_"))
                            .map(String::from)
                    })
                    .or_else(|| {
                        state
                            .store
                            .lock()
                            .unwrap()
                            .list_runs(1)
                            .ok()
                            .and_then(|runs| {
                                runs.first()
                                    .and_then(|r| r["run_id"].as_str().map(String::from))
                            })
                    })
            };

            let Some(rid) = resolved_run_id else {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "approval.create requires a run_id (or at least one existing bundle run)",
                    None,
                );
            };
            let corr = format!("corr_{}", Uuid::now_v7().simple());
            let prompt = json!({
                "title": title,
                "bundle_id": bundle_id,
                "rationale": rationale,
                "suggestion": suggestion,
                "candidate_yaml": candidate_yaml,
                "guardrails": guardrail_report,
                "source": "hotwash",
            });
            let res = {
                state.store.lock().unwrap().open_escalation_or_approval(
                    "approval",
                    &rid,
                    Some("hotwash"),
                    seat_id_opt.as_deref(),
                    &corr,
                    "orchestrator",
                    &prompt,
                )
            };
            match res {
                Ok(record_id) => jsonrpc_ok(
                    id,
                    json!({ "record_id": record_id, "status": "pending", "run_id": rid }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        // ── Stage 7: Opt-in Semantic Memory RPCs ────────────────────────────
        (ClientRole::Control | ClientRole::Adapter { .. }, "memory.list") => {
            let req_scope = params.get("scope").and_then(|v| v.as_str());
            let req_scope_key = params.get("scope_key").and_then(|v| v.as_str());
            let kind = params
                .get("kind")
                .or_else(|| params.get("category"))
                .and_then(|v| v.as_str());
            let tier = params.get("tier").and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let (enabled, hot_count, cold_count, hot_days, cold_days, res) = {
                let st = state.store.lock().unwrap();
                let (eff_scope, eff_key): (Option<String>, Option<String>) =
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let own_run = adapter_seat_run_id(&st, auth_sid);
                        if req_scope.is_some_and(|s| s.eq_ignore_ascii_case("run"))
                            && let Some(ref rid) = own_run
                        {
                            (Some("run".to_string()), Some(rid.clone()))
                        } else {
                            (Some("seat".to_string()), Some(auth_sid.clone()))
                        }
                    } else {
                        (
                            req_scope.map(String::from),
                            req_scope_key.map(String::from),
                        )
                    };
                let (hc, cc) = st.memory_tier_counts().unwrap_or((0, 0));
                (
                    st.semantic_memory_enabled(),
                    hc,
                    cc,
                    st.memory_hot_to_cold_days(),
                    st.memory_cold_rolloff_days(),
                    st.list_memories_by_tier(
                        eff_scope.as_deref(),
                        eff_key.as_deref(),
                        kind,
                        tier,
                        limit,
                    ),
                )
            };
            match res {
                Ok(memories) => jsonrpc_ok(
                    id,
                    json!({
                        "enabled": enabled,
                        "hot_count": hot_count,
                        "cold_count": cold_count,
                        "hot_to_cold_days": hot_days,
                        "cold_rolloff_days": cold_days,
                        "memories": memories
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "memory.search") => {
            let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let req_scope = params.get("scope").and_then(|v| v.as_str());
            let req_scope_key = params.get("scope_key").and_then(|v| v.as_str());
            let kind = params
                .get("kind")
                .or_else(|| params.get("category"))
                .and_then(|v| v.as_str());
            let tier = params.get("tier").and_then(|v| v.as_str());
            let skip_cold = params
                .get("skip_cold")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
            let res = {
                let mut st = state.store.lock().unwrap();
                let (eff_scope, eff_key): (Option<String>, Option<String>) =
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let own_run = adapter_seat_run_id(&st, auth_sid);
                        if req_scope.is_some_and(|s| s.eq_ignore_ascii_case("run"))
                            && let Some(ref rid) = own_run
                        {
                            (Some("run".to_string()), Some(rid.clone()))
                        } else {
                            (Some("seat".to_string()), Some(auth_sid.clone()))
                        }
                    } else {
                        (
                            req_scope.map(String::from),
                            req_scope_key.map(String::from),
                        )
                    };
                st.search_memories_tiered(
                    query,
                    eff_scope.as_deref(),
                    eff_key.as_deref(),
                    kind,
                    tier,
                    !skip_cold,
                    None,
                    limit,
                )
            };
            match res {
                Ok(outcome) => jsonrpc_ok(
                    id,
                    json!({
                        "memories": outcome.memories,
                        "tier_used": outcome.tier_used,
                        "checked_cold": outcome.checked_cold,
                        "skipped_cold": outcome.skipped_cold,
                        "promoted_from_cold": outcome.promoted_from_cold,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "memory.add") => {
            let mut input: MemoryInput = match serde_json::from_value(params.clone()) {
                Ok(i) => i,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid memory payload: {e}"),
                        None,
                    );
                }
            };
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let sc = input.scope.trim();
                if sc.is_empty() || sc.eq_ignore_ascii_case("global") {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters cannot write empty or global-scoped memories",
                        None,
                    );
                }
                let own_run = {
                    let st = state.store.lock().unwrap();
                    adapter_seat_run_id(&st, auth_sid)
                };
                if sc.eq_ignore_ascii_case("run") {
                    let Some(rid) = own_run else {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            "FORBIDDEN_SCOPE: seat is not bound to an active run",
                            None,
                        );
                    };
                    input.scope = "run".to_string();
                    input.scope_key = rid;
                } else {
                    input.scope = "seat".to_string();
                    input.scope_key = auth_sid.clone();
                }
                input.pinned = false;
            }
            let res = { state.store.lock().unwrap().upsert_memory(input) };
            match res {
                Ok(mem) => jsonrpc_ok(id, json!({ "memory": mem })),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "memory.pin") => {
            let Some(memory_id) = params.get("memory_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.memory_id", None);
            };
            let pinned = params
                .get("pinned")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .set_memory_pinned(memory_id, pinned)
            };
            match res {
                Ok(mem) => jsonrpc_ok(id, json!({ "memory": mem })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "memory.delete") => {
            let Some(memory_id) = params.get("memory_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.memory_id", None);
            };
            let res = { state.store.lock().unwrap().delete_memory(memory_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "deleted": deleted, "memory_id": memory_id })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "memory.prune" | "memory.maintain") => {
            let hot_to_cold_days = params
                .get("hot_to_cold_days")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let cold_rolloff_days = params
                .get("cold_rolloff_days")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let batch_limit = params
                .get("batch_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(500) as usize;
            let res = {
                let mut st = state.store.lock().unwrap();
                let maint =
                    st.maintain_memory_tiers(hot_to_cold_days, cold_rolloff_days, batch_limit);
                let ckpt = st.compact_and_checkpoint().ok();
                maint.map(|report| (report, ckpt))
            };
            match res {
                Ok((report, ckpt)) => jsonrpc_ok(
                    id,
                    json!({
                        "pruned": report.pruned_expired + report.rolled_off_cold,
                        "demoted_to_cold": report.demoted_to_cold,
                        "rolled_off_cold": report.rolled_off_cold,
                        "pruned_expired": report.pruned_expired,
                        "hot_count": report.hot_count,
                        "cold_count": report.cold_count,
                        "hot_to_cold_days": report.hot_to_cold_days,
                        "cold_rolloff_days": report.cold_rolloff_days,
                        "checkpoint": ckpt,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        // ── Stage 7: Optional & Configurable Cron Schedules RPCs ────────────
        (ClientRole::Control, "schedule.list") => {
            let (cron_enabled, res) = {
                let st = state.store.lock().unwrap();
                (st.cron_scheduler_enabled(), st.list_schedules())
            };
            match res {
                Ok(schedules) => jsonrpc_ok(
                    id,
                    json!({ "cron_scheduler_enabled": cron_enabled, "schedules": schedules }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "schedule.upsert") => {
            let input: CronScheduleInput = match serde_json::from_value(params.clone()) {
                Ok(i) => i,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid schedule payload: {e}"),
                        None,
                    );
                }
            };
            if let Err(msg) = ensure_hotwash_registered_if_needed(state, &input.bundle_id) {
                return jsonrpc_err(id, ERR_BUNDLE_VALIDATION_FAILED, msg, None);
            }
            let res = { state.store.lock().unwrap().upsert_schedule(input) };
            match res {
                Ok(sch) => jsonrpc_ok(id, json!({ "schedule": sch })),
                Err(StorageError::Conflict(msg)) => jsonrpc_err(id, ERR_CONFLICT, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "schedule.toggle") => {
            let Some(schedule_id) = params.get("schedule_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.schedule_id", None);
            };
            let enabled = params
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .set_schedule_enabled(schedule_id, enabled)
            };
            match res {
                Ok(sch) => jsonrpc_ok(id, json!({ "schedule": sch })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "schedule.delete") => {
            let Some(schedule_id) = params.get("schedule_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.schedule_id", None);
            };
            let res = { state.store.lock().unwrap().delete_schedule(schedule_id) };
            match res {
                Ok(deleted) => {
                    jsonrpc_ok(id, json!({ "deleted": deleted, "schedule_id": schedule_id }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "schedule.run_now") => {
            let Some(schedule_id) = params.get("schedule_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.schedule_id", None);
            };
            let (sch, hotwash_active) = {
                let st = state.store.lock().unwrap();
                match st.get_schedule(schedule_id) {
                    Ok(s) => (s, st.hotwash_active()),
                    Err(StorageError::NotFound(msg)) => return jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            };
            if sch.bundle_id == "lattice.hotwash"
                && !hotwash_active
                && sch.harness_override.as_deref().map(str::trim).unwrap_or("").is_empty()
            {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "Hotwash is disabled or has no harness configured. Enable it with: lattice settings set --hotwash-enabled true --hotwash-harness <harness|auto> [--hotwash-model <model|auto>]",
                    None,
                );
            }
            if let Err(msg) = ensure_hotwash_registered_if_needed(state, &sch.bundle_id) {
                return jsonrpc_err(id, ERR_BUNDLE_VALIDATION_FAILED, msg, None);
            }
            let started = {
                state.store.lock().unwrap().start_bundle_run(
                    &sch.bundle_id,
                    sch.bundle_version.as_deref(),
                    &sch.inputs,
                    None,
                    None,
                )
            };
            match started {
                Ok((run_id, ver)) => {
                    let _ = state.store.lock().unwrap().mark_schedule_triggered(
                        &sch.schedule_id,
                        &run_id,
                        UtcDateTime::now(),
                    );
                    let eng = state.engine.clone();
                    let rid = run_id.clone();
                    let h_ov = sch.harness_override.clone();
                    tokio::spawn(async move {
                        let _ = eng.execute_run(&rid, h_ov).await;
                    });
                    jsonrpc_ok(
                        id,
                        json!({
                            "run_id": run_id,
                            "bundle_id": sch.bundle_id,
                            "bundle_version": ver,
                            "schedule_id": sch.schedule_id,
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "trace.list") => {
            let run_id = params.get("run_id").and_then(|v| v.as_str());
            let bundle_id = params.get("bundle_id").and_then(|v| v.as_str());
            let harness = params.get("harness").and_then(|v| v.as_str());
            let seat_id = match &*role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.as_str()),
                _ => params.get("seat_id").and_then(|v| v.as_str()),
            };
            let trace_id = params.get("trace_id").and_then(|v| v.as_str());
            let kind = params.get("kind").and_then(|v| v.as_str());
            let status = params.get("status").and_then(|v| v.as_str());
            let query = params.get("query").and_then(|v| v.as_str());
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(200)
                .clamp(1, 2000) as usize;
            let res = state.concurrent_store.list_traces_filtered(
                run_id, bundle_id, harness, seat_id, trace_id, kind, status, query, limit,
            );
            let (retention_days, export_snap) = {
                let st = state.store.lock().unwrap();
                (
                    st.trace_retention_days(),
                    state.trace_bridge.export_snapshot(&st),
                )
            };
            match res {
                Ok((traces, total)) => jsonrpc_ok(
                    id,
                    json!({
                        "traces": traces,
                        "total": total,
                        "retention_days": retention_days,
                        "max_retention_days": lattice_storage::MAX_TRACE_RETENTION_DAYS,
                        "otlp_ingest": {
                            "enabled": state.trace_bridge.ingest_endpoint().is_some(),
                            "bind": state.trace_bridge.ingest_bind(),
                            "endpoint": state.trace_bridge.ingest_endpoint(),
                        },
                        "otlp_export": export_snap,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "trace.ingest") => {
            let mut params = params;
            let allow_daemon_transcript_reads =
                !is_remote_mesh && !matches!(role, ClientRole::Adapter { .. });
            if is_remote_mesh
                && let Some(obj) = params.as_object_mut()
            {
                // Anti-exfiltration: remote mesh peers must NEVER trigger daemon-side reads of
                // local ~/.claude, ~/.grok, or ~/.gemini transcript files into a trace.
                obj.remove("transcript_path");
                obj.remove("transcriptPath");
                if let Some(attrs) = obj.get_mut("attributes").and_then(|v| v.as_object_mut()) {
                    attrs.remove("transcript_path");
                    attrs.remove("transcriptPath");
                }
            }
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
                && let Some(obj) = params.as_object_mut()
            {
                // Pin adapter-submitted traces to the authenticated seat & run, block span overwrite
                // by ID, and prevent daemon-side local transcript file reads.
                let own_run = {
                    let st = state.store.lock().unwrap();
                    adapter_seat_run_id(&st, auth_sid)
                };
                obj.insert("seat_id".to_string(), json!(auth_sid));
                match own_run {
                    Some(rid) => {
                        obj.insert("run_id".to_string(), json!(rid));
                    }
                    None => {
                        obj.remove("run_id");
                    }
                }
                obj.remove("bundle_id");
                obj.remove("bundle_version");
                obj.remove("transcript_path");
                obj.remove("transcriptPath");
                obj.remove("span_id");
                obj.remove("pre_span_id");
                obj.remove("completed_parent_span_id");
                if let Some(attrs) = obj.get_mut("attributes").and_then(|v| v.as_object_mut()) {
                    attrs.remove("transcript_path");
                    attrs.remove("transcriptPath");
                }
            }
            state
                .trace_bridge
                .correlate_and_enrich_span(&mut params, allow_daemon_transcript_reads);
            // Round 2 critical guard: suppress internal LLM-as-Judge self-traces so judge calls
            // never pollute production traces or trigger infinite online-eval recursion!
            if is_internal_eval_judge_span(&params) {
                return jsonrpc_ok(
                    id,
                    json!({
                        "skipped": true,
                        "reason": "eval_judge_self_trace",
                        "forwarded": false,
                    }),
                );
            }
            if let Some(dedup_id) = params
                .get("deduplicated_span_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                return jsonrpc_ok(
                    id,
                    json!({
                        "span_id": dedup_id,
                        "deduplicated": true,
                        "forwarded": false,
                    }),
                );
            }
            let explicit_span_id = params
                .get("pre_span_id")
                .or_else(|| params.get("span_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from);
            let completed_parent_span_id = params
                .get("completed_parent_span_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from);
            let trace_id = params
                .get("trace_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("tr_{}", Uuid::now_v7().simple()));
            let parent_span_id = params
                .get("parent_span_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let bundle_id = params.get("bundle_id").and_then(|v| v.as_str());
            let bundle_version = params.get("bundle_version").and_then(|v| v.as_str());
            let run_id = params.get("run_id").and_then(|v| v.as_str());
            let agent = params
                .get("agent")
                .or_else(|| params.get("harness"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("harness");
            let raw_attrs = params.get("attributes").cloned().unwrap_or_else(|| json!({}));
            let inferred_seat_id = params
                .get("seat_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .or_else(|| {
                    if agent.eq_ignore_ascii_case("opencode") {
                        let data_dir = state.store.lock().unwrap().data_dir().to_path_buf();
                        let cwd = raw_attrs.get("cwd").and_then(|v| v.as_str());
                        resolve_live_harness_seat_id(&data_dir, &state.pty, "opencode", cwd)
                    } else {
                        None
                    }
                });
            let seat_id = inferred_seat_id.as_deref();
            let correlation_id = params.get("correlation_id").and_then(|v| v.as_str());
            let kind = params
                .get("kind")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("hook");
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("harness.event");
            let status = params
                .get("status")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("ok");
            let latency_ms = params.get("latency_ms").and_then(|v| v.as_i64());
            let input_tokens = params.get("input_tokens").and_then(|v| v.as_i64());
            let output_tokens = params.get("output_tokens").and_then(|v| v.as_i64());
            let cost_usd = params.get("cost_usd").and_then(|v| v.as_f64());
            let attrs = trace_bridge::redact_secrets_value(&raw_attrs);

            let res = {
                let mut st = state.store.lock().unwrap();
                let recorded = st.record_trace_span_with_id(
                    explicit_span_id.as_deref(),
                    &trace_id,
                    parent_span_id,
                    bundle_id,
                    bundle_version,
                    run_id,
                    seat_id,
                    Some(agent),
                    correlation_id,
                    kind,
                    name,
                    status,
                    latency_ms,
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    &attrs,
                );
                if recorded.is_ok()
                    && let Some(ref completed_pid) = completed_parent_span_id
                {
                    let _ = st.complete_trace_span(completed_pid, status, latency_ms);
                }
                recorded
            };
            match res {
                Ok(span_id) => {
                    let forwarded = trace_bridge::spawn_forward_if_enabled(
                        state.store.clone(),
                        state.trace_bridge.clone(),
                        json!({
                            "span_id": span_id,
                            "trace_id": trace_id,
                            "parent_span_id": parent_span_id,
                            "seat_id": seat_id,
                            "agent": agent,
                            "kind": kind,
                            "name": name,
                            "status": status,
                            "latency_ms": latency_ms,
                            "input_tokens": input_tokens,
                            "output_tokens": output_tokens,
                            "cost_usd": cost_usd,
                            "attributes": attrs,
                        }),
                    );
                    jsonrpc_ok(
                        id,
                        json!({
                            "span_id": span_id,
                            "trace_id": trace_id,
                            "parent_span_id": parent_span_id,
                            "latency_ms": latency_ms,
                            "cost_usd": cost_usd,
                            "forwarded": forwarded,
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "trace.prune") => {
            let purge_all = params
                .get("all")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = if purge_all {
                state.store.lock().unwrap().purge_all_traces()
            } else {
                let retention_days = params
                    .get("retention_days")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let max_spans = params
                    .get("max_spans")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                state
                    .store
                    .lock()
                    .unwrap()
                    .prune_old_traces(retention_days, max_spans)
            };
            match res {
                Ok(report) => jsonrpc_ok(id, report),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "trace.purge") => {
            let res = { state.store.lock().unwrap().purge_all_traces() };
            match res {
                Ok(report) => jsonrpc_ok(id, report),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "trace.status") => {
            let (span_count, disk_bytes, retention_days, max_spans, export_snap) = {
                let st = state.store.lock().unwrap();
                let (sc, db) = st.trace_stats().unwrap_or((0, 0));
                (
                    sc,
                    db,
                    st.trace_retention_days(),
                    st.trace_max_spans(),
                    state.trace_bridge.export_snapshot(&st),
                )
            };
            jsonrpc_ok(
                id,
                json!({
                    "span_count": span_count,
                    "disk_bytes": disk_bytes,
                    "retention_days": retention_days,
                    "max_retention_days": lattice_storage::MAX_TRACE_RETENTION_DAYS,
                    "max_spans": max_spans,
                    "otlp_ingest": {
                        "enabled": state.trace_bridge.ingest_endpoint().is_some(),
                        "bind": state.trace_bridge.ingest_bind(),
                        "endpoint": state.trace_bridge.ingest_endpoint(),
                    },
                    "otlp_export": export_snap,
                    "harnesses": trace_bridge::detect_harness_trace_status(),
                }),
            )
        }
        (ClientRole::Control, "trace.enable") => {
            let auto = params.get("auto").and_then(|v| v.as_bool()).unwrap_or(false);
            let force = params.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut list: Vec<String> = Vec::new();
            if let Some(arr) = params.get("harnesses").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        for part in s.split(',') {
                            let p = part.trim();
                            if !p.is_empty() {
                                list.push(p.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(single) = params.get("harness").and_then(|v| v.as_str()) {
                for part in single.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        list.push(p.to_string());
                    }
                }
            }
            let report = trace_bridge::enable_harness_traces(&list, auto, force);
            jsonrpc_ok(id, report)
        }
        (ClientRole::Control, "trace.disable") => {
            let all = params.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut list: Vec<String> = Vec::new();
            if let Some(arr) = params.get("harnesses").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        for part in s.split(',') {
                            let p = part.trim();
                            if !p.is_empty() {
                                list.push(p.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(single) = params.get("harness").and_then(|v| v.as_str()) {
                for part in single.split(',') {
                    let p = part.trim();
                    if !p.is_empty() {
                        list.push(p.to_string());
                    }
                }
            }
            let report = trace_bridge::disable_harness_traces(&list, all);
            jsonrpc_ok(id, report)
        }
        (ClientRole::Control, "metrics.summary") => {
            let run_id = params.get("run_id").and_then(|v| v.as_str());
            let bundle_id = params.get("bundle_id").and_then(|v| v.as_str());
            let harness_filter = params.get("harness").and_then(|v| v.as_str());
            let res = state
                .concurrent_store
                .list_traces_filtered(
                    run_id,
                    bundle_id,
                    harness_filter,
                    None,
                    None,
                    None,
                    None,
                    None,
                    2000,
                )
                .map(|(rows, _)| rows);
            match res {
                Ok(traces) => {
                    let mut total_in: u64 = 0;
                    let mut total_out: u64 = 0;
                    let mut total_cached: u64 = 0;
                    let mut total_tools: u64 = 0;
                    let mut total_cost: f64 = 0.0;
                    let mut any_cost = false;
                    let mut agent_spans: u64 = 0;
                    let mut ok_agent_spans: u64 = 0;
                    let mut total_agent_latency_ms: u64 = 0;
                    let mut max_agent_latency_ms: u64 = 0;
                    let mut tool_breakdown: HashMap<String, u64> = HashMap::new();
                    let mut by_bundle: HashMap<String, Value> = HashMap::new();
                    let mut by_harness: HashMap<String, Value> = HashMap::new();

                    for tr in &traces {
                        let kind = tr["kind"].as_str().unwrap_or("");
                        if !matches!(kind, "agent" | "llm" | "tool" | "turn" | "session" | "hook") {
                            continue;
                        }
                        agent_spans += 1;
                        let is_ok = tr["status"].as_str() == Some("ok");
                        if is_ok {
                            ok_agent_spans += 1;
                        }
                        let tin = tr["input_tokens"].as_u64().unwrap_or(0);
                        let tout = tr["output_tokens"].as_u64().unwrap_or(0);
                        let lat = tr["latency_ms"].as_u64().unwrap_or(0);
                        let attrs = &tr["attributes"];
                        let cached = tr["cache_read_tokens"]
                            .as_u64()
                            .or_else(|| attrs["cache_read_tokens"].as_u64())
                            .or_else(|| attrs["cached_input_tokens"].as_u64())
                            .unwrap_or(0);
                        let tools = attrs["tool_calls"]
                            .as_u64()
                            .unwrap_or(if kind == "tool" { 1 } else { 0 });

                        total_in = total_in.saturating_add(tin);
                        total_out = total_out.saturating_add(tout);
                        total_cached = total_cached.saturating_add(cached);
                        total_tools = total_tools.saturating_add(tools);
                        total_agent_latency_ms = total_agent_latency_ms.saturating_add(lat);
                        max_agent_latency_ms = max_agent_latency_ms.max(lat);
                        let cache_write = attrs["cache_write_tokens"]
                            .as_u64()
                            .or_else(|| attrs["cache_creation_input_tokens"].as_u64())
                            .unwrap_or(0);
                        let span_cost = tr["cost_usd"]
                            .as_f64()
                            .filter(|c| *c > 0.0)
                            .or_else(|| {
                                trace_bridge::estimate_cost_usd_full(
                                    tr["model"].as_str(),
                                    tr["harness"].as_str(),
                                    tin as i64,
                                    cached as i64,
                                    cache_write as i64,
                                    tout as i64,
                                )
                            });
                        if let Some(c) = span_cost {
                            total_cost += c;
                            any_cost = true;
                        }
                        if let Some(tb) = attrs["tool_breakdown"].as_object() {
                            for (k, v) in tb {
                                *tool_breakdown.entry(k.clone()).or_insert(0) +=
                                    v.as_u64().unwrap_or(0);
                            }
                        } else if let Some(tn) = attrs["tool_name"].as_str() {
                            *tool_breakdown.entry(tn.to_string()).or_insert(0) += 1;
                        }

                        if let Some(bid) = tr["bundle_id"].as_str() {
                            let entry = by_bundle.entry(bid.to_string()).or_insert_with(|| {
                                json!({
                                    "bundle_id": bid,
                                    "agent_turns": 0u64,
                                    "ok_turns": 0u64,
                                    "input_tokens": 0u64,
                                    "output_tokens": 0u64,
                                    "cached_input_tokens": 0u64,
                                    "tool_calls": 0u64,
                                    "total_latency_ms": 0u64,
                                    "max_latency_ms": 0u64,
                                })
                            });
                            entry["agent_turns"] =
                                json!(entry["agent_turns"].as_u64().unwrap_or(0) + 1);
                            if is_ok {
                                entry["ok_turns"] =
                                    json!(entry["ok_turns"].as_u64().unwrap_or(0) + 1);
                            }
                            entry["input_tokens"] =
                                json!(entry["input_tokens"].as_u64().unwrap_or(0) + tin);
                            entry["output_tokens"] =
                                json!(entry["output_tokens"].as_u64().unwrap_or(0) + tout);
                            entry["cached_input_tokens"] =
                                json!(entry["cached_input_tokens"].as_u64().unwrap_or(0) + cached);
                            entry["tool_calls"] =
                                json!(entry["tool_calls"].as_u64().unwrap_or(0) + tools);
                            entry["total_latency_ms"] =
                                json!(entry["total_latency_ms"].as_u64().unwrap_or(0) + lat);
                            entry["max_latency_ms"] =
                                json!(entry["max_latency_ms"].as_u64().unwrap_or(0).max(lat));
                        }

                        let hname = tr["harness"].as_str().unwrap_or("lattice").to_string();
                        let hentry = by_harness.entry(hname.clone()).or_insert_with(|| {
                            json!({
                                "harness": hname,
                                "spans": 0u64,
                                "ok_spans": 0u64,
                                "input_tokens": 0u64,
                                "cache_read_tokens": 0u64,
                                "output_tokens": 0u64,
                                "cost_usd": 0.0f64,
                                "tool_calls": 0u64,
                                "total_latency_ms": 0u64,
                            })
                        });
                        hentry["spans"] = json!(hentry["spans"].as_u64().unwrap_or(0) + 1);
                        if is_ok {
                            hentry["ok_spans"] =
                                json!(hentry["ok_spans"].as_u64().unwrap_or(0) + 1);
                        }
                        hentry["input_tokens"] =
                            json!(hentry["input_tokens"].as_u64().unwrap_or(0) + tin);
                        hentry["cache_read_tokens"] =
                            json!(hentry["cache_read_tokens"].as_u64().unwrap_or(0) + cached);
                        hentry["output_tokens"] =
                            json!(hentry["output_tokens"].as_u64().unwrap_or(0) + tout);
                        if let Some(c) = span_cost {
                            let prev = hentry["cost_usd"].as_f64().unwrap_or(0.0);
                            hentry["cost_usd"] =
                                json!(((prev + c) * 1_000_000.0).round() / 1_000_000.0);
                        }
                        hentry["tool_calls"] =
                            json!(hentry["tool_calls"].as_u64().unwrap_or(0) + tools);
                        hentry["total_latency_ms"] =
                            json!(hentry["total_latency_ms"].as_u64().unwrap_or(0) + lat);
                    }

                    let mut bundles_vec: Vec<Value> = by_bundle.into_values().collect();
                    bundles_vec.sort_by(|a, b| {
                        let ta = a["input_tokens"].as_u64().unwrap_or(0)
                            + a["output_tokens"].as_u64().unwrap_or(0);
                        let tb = b["input_tokens"].as_u64().unwrap_or(0)
                            + b["output_tokens"].as_u64().unwrap_or(0);
                        tb.cmp(&ta)
                    });
                    let mut harness_vec: Vec<Value> = by_harness.into_values().collect();
                    harness_vec.sort_by(|a, b| {
                        b["spans"]
                            .as_u64()
                            .unwrap_or(0)
                            .cmp(&a["spans"].as_u64().unwrap_or(0))
                    });

                    jsonrpc_ok(
                        id,
                        json!({
                            "totals": {
                                "spans": agent_spans,
                                "agent_turns": agent_spans,
                                "ok_turns": ok_agent_spans,
                                "input_tokens": total_in,
                                "output_tokens": total_out,
                                "total_tokens": total_in.saturating_add(total_out),
                                "cached_input_tokens": total_cached,
                                "tool_calls": total_tools,
                                "tool_breakdown": tool_breakdown,
                                "avg_latency_ms": if agent_spans > 0 { total_agent_latency_ms / agent_spans } else { 0 },
                                "max_latency_ms": max_agent_latency_ms,
                                "cost_usd": if any_cost {
                                    json!((total_cost * 1_000_000.0).round() / 1_000_000.0)
                                } else {
                                    json!(0.0)
                                },
                            },
                            "by_bundle": bundles_vec,
                            "by_harness": harness_vec,
                            "spans": traces,
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.run") => {
            if is_remote_mesh {
                let candidate_has_sandbox = params
                    .get("candidate_yaml")
                    .and_then(|v| v.as_str())
                    .and_then(|y| parse_yaml_1_2(y).ok())
                    .is_some_and(|doc| json_contains_sandbox_evaluator(&doc));
                if json_contains_sandbox_evaluator(&params) || candidate_has_sandbox {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peers cannot run sandbox evaluators (even if LATTICE_EVAL_ALLOW_SANDBOX=1)",
                        None,
                    );
                }
            }
            let Some(target_bundle_id) = params.get("bundle_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.bundle_id", None);
            };
            let candidate_yaml = params.get("candidate_yaml").and_then(|v| v.as_str());
            let auto_apply = params
                .get("auto_apply")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut st = state.store.lock().unwrap();
            match run_local_evaluation(
                &mut st,
                &state.schemas,
                target_bundle_id,
                candidate_yaml,
                auto_apply,
            ) {
                Ok(report) => jsonrpc_ok(id, report),
                Err(EvalError::GuardrailBlocked(reason)) => {
                    jsonrpc_err(id, ERR_CONFLICT, format!("SEC-03_GUARDRAIL_BLOCKED: {reason}"), None)
                }
                Err(EvalError::Validation(msg)) => jsonrpc_err(
                    id,
                    ERR_BUNDLE_VALIDATION_FAILED,
                    "BUNDLE_VALIDATION_FAILED",
                    Some(json!({ "details": msg })),
                ),
                Err(EvalError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(EvalError::Storage(StorageError::VersionImmutable(b, v))) => jsonrpc_err(
                    id,
                    ERR_VERSION_IMMUTABLE,
                    format!("VERSION_IMMUTABLE: {b}@{v}"),
                    None,
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        // ── LLM-as-Judge Decision Models, Persistent Eval Datasets & Loop Runner ──
        (ClientRole::Control, "eval.judge.models") => {
            let runner = state.eval_runner.clone();
            let catalogs = tokio::task::spawn_blocking(move || runner.discover_catalogs())
                .await
                .unwrap_or_default();
            let authenticated_count = catalogs
                .iter()
                .filter(|c| c.installed && c.authenticated)
                .count();
            jsonrpc_ok(
                id,
                json!({
                    "harnesses": catalogs,
                    "authenticated_count": authenticated_count,
                    "decision_modes": lattice_storage::EVAL_DECISION_MODES,
                }),
            )
        }
        (ClientRole::Control, "eval.judge.get" | "eval.judge.status") => {
            let runner = state.eval_runner.clone();
            let cfg = { state.store.lock().unwrap().eval_judge_config() };
            let snap = tokio::task::spawn_blocking(move || runner.judge_status())
                .await
                .unwrap_or_default();
            jsonrpc_ok(
                id,
                json!({
                    "config": cfg,
                    "status": snap,
                    "fallback_active": snap.fallback_active,
                    "fallback_reason": snap.fallback_reason,
                }),
            )
        }
        (ClientRole::Control, "eval.judge.set") => {
            let mut cfg = { state.store.lock().unwrap().eval_judge_config() };
            if let Some(h) = params.get("harness").and_then(|v| v.as_str()) {
                cfg.harness = h.trim().to_string();
            }
            if let Some(m) = params.get("model").and_then(|v| v.as_str()) {
                cfg.model = m.trim().to_string();
            }
            if let Some(th) = params.get("pass_threshold").and_then(|v| v.as_f64()) {
                cfg.pass_threshold = th.clamp(0.0, 1.0);
            }
            if let Some(dm) = params.get("decision_mode").and_then(|v| v.as_str()) {
                cfg.decision_mode = normalize_decision_mode(dm).to_string();
            }
            if let Some(fb_arr) = params.get("fallback_chain").and_then(|v| v.as_array()) {
                cfg.fallback_chain = fb_arr
                    .iter()
                    .filter_map(|e| {
                        let h = e.get("harness")?.as_str()?.trim();
                        let m = e.get("model")?.as_str()?.trim();
                        if h.is_empty() {
                            return None;
                        }
                        Some(EvalJudgeFallbackEntry {
                            harness: h.to_string(),
                            model: if m.is_empty() {
                                "auto".to_string()
                            } else {
                                m.to_string()
                            },
                        })
                    })
                    .collect();
            }
            if let Err(e) = state.store.lock().unwrap().save_eval_judge_config(&cfg) {
                return jsonrpc_err(id, -32603, e.to_string(), None);
            }
            let runner = state.eval_runner.clone();
            let snap = tokio::task::spawn_blocking(move || runner.judge_status())
                .await
                .unwrap_or_default();
            jsonrpc_ok(
                id,
                json!({
                    "config": cfg,
                    "status": snap,
                    "fallback_active": snap.fallback_active,
                    "fallback_reason": snap.fallback_reason,
                }),
            )
        }
        (ClientRole::Control, "eval.dataset.create") => {
            let input: EvalDatasetCreateInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid dataset input: {e}"),
                        None,
                    );
                }
            };
            let initial_items: Vec<EvalDatasetItemInput> = params
                .get("items")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let res = {
                let mut st = state.store.lock().unwrap();
                match st.create_eval_dataset(&input) {
                    Ok(ds) if !initial_items.is_empty() => st
                        .add_eval_dataset_items(&ds.dataset_id, &initial_items)
                        .map(|(updated, _)| updated),
                    other => other,
                }
            };
            match res {
                Ok(ds) => jsonrpc_ok(id, json!({ "dataset": ds })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.dataset.list") => {
            let res = { state.store.lock().unwrap().list_eval_datasets() };
            match res {
                Ok(datasets) => {
                    jsonrpc_ok(id, json!({ "datasets": datasets, "total": datasets.len() }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.dataset.get") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let res = { state.store.lock().unwrap().get_eval_dataset(dataset_id) };
            match res {
                Ok(ds) => jsonrpc_ok(id, json!({ "dataset": ds })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.dataset.items") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let version = params.get("version").and_then(|v| v.as_u64());
            let include_archived = params
                .get("include_archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .list_eval_dataset_items_at_version(
                        dataset_id,
                        version,
                        include_archived,
                        offset,
                        limit,
                    )
            };
            match res {
                Ok((items, total)) => jsonrpc_ok(
                    id,
                    json!({
                        "items": items,
                        "total": total,
                        "version": version,
                        "offset": offset,
                        "limit": limit,
                    }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.dataset.add_items") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let dedupe = params
                .get("dedupe")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let items: Vec<EvalDatasetItemInput> = match params
                .get("items")
                .ok_or_else(|| "missing params.items".to_string())
                .and_then(|v| serde_json::from_value(v.clone()).map_err(|e| e.to_string()))
            {
                Ok(v) => v,
                Err(msg) => return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            };
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .add_eval_dataset_items_dedup(dataset_id, &items, dedupe)
            };
            match res {
                Ok((ds, added, skipped_dupes)) => jsonrpc_ok(
                    id,
                    json!({
                        "dataset": ds,
                        "added": added.len(),
                        "skipped_duplicates": skipped_dupes,
                    }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.dataset.item.update") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let Some(item_id) = params.get("item_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.item_id", None);
            };
            let patch: EvalDatasetItemUpdateInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid item update params: {e}"),
                        None,
                    );
                }
            };
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .update_eval_dataset_item(dataset_id, item_id, &patch)
            };
            match res {
                Ok(item) => jsonrpc_ok(id, json!({ "item": item })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.dataset.item.archive") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let Some(item_id) = params.get("item_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.item_id", None);
            };
            let archived = params
                .get("archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .archive_eval_dataset_item(dataset_id, item_id, archived)
            };
            match res {
                Ok(item) => jsonrpc_ok(id, json!({ "item": item })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.dataset.item.delete") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let Some(item_id) = params.get("item_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.item_id", None);
            };
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .delete_eval_dataset_item(dataset_id, item_id)
            };
            match res {
                Ok(deleted) => jsonrpc_ok(
                    id,
                    json!({ "dataset_id": dataset_id, "item_id": item_id, "deleted": deleted }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.dataset.import_traces") => {
            let dataset_id = params.get("dataset_id").and_then(|v| v.as_str());
            let name = params.get("name").and_then(|v| v.as_str());
            let description = params.get("description").and_then(|v| v.as_str());
            let harness = params.get("harness").and_then(|v| v.as_str()).map(String::from);
            let seat_id = params.get("seat_id").and_then(|v| v.as_str()).map(String::from);
            let query = params.get("query").and_then(|v| v.as_str()).map(String::from);
            let dedupe = params
                .get("dedupe")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
            let per_peer_timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };

            let collector = MultiMachineTraceCollector::new(state.store.clone());
            let collected = collector
                .collect(MultiMachineTraceQuery {
                    target_machines,
                    explicit_peers: Vec::new(),
                    harness: harness.clone(),
                    seat_id,
                    query,
                    limit,
                    per_peer_timeout_ms,
                })
                .await;

            let tags: Vec<String> = harness.into_iter().collect();
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .import_trace_envelopes_into_eval_dataset(
                        &collected.envelopes,
                        dataset_id,
                        name,
                        description,
                        tags,
                        dedupe,
                    )
            };
            match res {
                Ok((ds, added, skipped_dupes)) => jsonrpc_ok(
                    id,
                    json!({
                        "dataset": ds,
                        "imported_items": added,
                        "skipped_duplicates": skipped_dupes,
                        "envelopes_collected": collected.envelopes.len(),
                        "peer_status": collected.peer_status,
                    }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.dataset.delete") => {
            let Some(dataset_id) = params.get("dataset_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.dataset_id", None);
            };
            let res = { state.store.lock().unwrap().delete_eval_dataset(dataset_id) };
            match res {
                Ok(deleted) => {
                    jsonrpc_ok(id, json!({ "dataset_id": dataset_id, "deleted": deleted }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.run.start") => {
            let dataset_id = if let Some(ds_id) = params
                .get("dataset_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                ds_id.to_string()
            } else if params.get("from_traces").and_then(|v| v.as_bool()) == Some(true) {
                let name = params.get("name").and_then(|v| v.as_str());
                let harness = params.get("harness").and_then(|v| v.as_str());
                let seat_id = params.get("seat_id").and_then(|v| v.as_str());
                let query = params.get("query").and_then(|v| v.as_str());
                let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
                match state.store.lock().unwrap().import_traces_into_eval_dataset(
                    None,
                    name,
                    Some("Auto-created from traces for eval loop run"),
                    harness,
                    seat_id,
                    query,
                    limit,
                ) {
                    Ok((ds, _)) => ds.dataset_id,
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            } else {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "missing params.dataset_id (or pass from_traces: true)",
                    None,
                );
            };

            let evaluators: Vec<EvaluatorSpec> = params
                .get("evaluators")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            if is_remote_mesh
                && (evaluators
                    .iter()
                    .any(|e| evaluator_kind_is_sandbox(&e.kind))
                    || json_contains_sandbox_evaluator(&params))
            {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: remote mesh peers cannot run sandbox evaluators (even if LATTICE_EVAL_ALLOW_SANDBOX=1)",
                    None,
                );
            }
            let target_machines: Vec<String> = if is_remote_mesh {
                vec!["local".to_string()]
            } else {
                params
                    .get("target_machines")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default()
            };

            let req = EvalLoopStartRequest {
                name: params.get("name").and_then(|v| v.as_str()).map(String::from),
                dataset_id,
                dataset_version: params.get("dataset_version").and_then(|v| v.as_u64()),
                run_mode: params
                    .get("mode")
                    .or_else(|| params.get("run_mode"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
                rubric: params
                    .get("check_message")
                    .or_else(|| params.get("check"))
                    .or_else(|| params.get("rubric"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
                decision_mode: params
                    .get("decision_mode")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                pass_threshold: params.get("pass_threshold").and_then(|v| v.as_f64()),
                judge_harness: params
                    .get("judge_harness")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                judge_model: params
                    .get("judge_model")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                subject_harness: params
                    .get("subject_harness")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                subject_model: params
                    .get("subject_model")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                prompt_version: params
                    .get("prompt_version")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                git_commit: params
                    .get("git_commit")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                target_machines,
                max_judge_cost_usd: params.get("max_judge_cost_usd").and_then(|v| v.as_f64()),
                evaluators,
                concurrency: params
                    .get("concurrency")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
                max_items: params
                    .get("max_items")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize),
            };
            match state.eval_runner.start_loop_run(req) {
                Ok(run) => jsonrpc_ok(id, json!({ "eval_run": run })),
                Err(msg) => jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            }
        }
        (ClientRole::Control, "eval.run.list") => {
            let dataset_id = params.get("dataset_id").and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
            let res = { state.store.lock().unwrap().list_eval_runs(dataset_id, limit) };
            match res {
                Ok(runs) => jsonrpc_ok(id, json!({ "runs": runs, "total": runs.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.run.get" | "eval.run.status") => {
            let Some(eval_run_id) = params.get("eval_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.eval_run_id", None);
            };
            let res = { state.store.lock().unwrap().get_eval_run(eval_run_id) };
            match res {
                Ok(run) => jsonrpc_ok(id, json!({ "eval_run": run })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.run.resume") => {
            let Some(eval_run_id) = params.get("eval_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.eval_run_id", None);
            };
            if is_remote_mesh {
                let has_sandbox = state
                    .store
                    .lock()
                    .unwrap()
                    .get_eval_run(eval_run_id)
                    .ok()
                    .is_some_and(|run| json_contains_sandbox_evaluator(&run.evaluators));
                if has_sandbox {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peers cannot resume eval runs containing sandbox evaluators",
                        None,
                    );
                }
            }
            let concurrency = params
                .get("concurrency")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            match state.eval_runner.resume_loop_run(eval_run_id, concurrency) {
                Ok(run) => jsonrpc_ok(id, json!({ "eval_run": run })),
                Err(msg) => jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            }
        }
        (ClientRole::Control, "eval.run.compare") => {
            let Some(baseline_run_id) = params.get("baseline_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.baseline_run_id", None);
            };
            let Some(candidate_run_id) = params.get("candidate_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.candidate_run_id", None);
            };
            match state.eval_runner.compare_runs(baseline_run_id, candidate_run_id) {
                Ok(diff) => jsonrpc_ok(id, diff),
                Err(msg) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
            }
        }
        (ClientRole::Control, "eval.judge.calibrate") => {
            let score_name = params.get("score_name").and_then(|v| v.as_str());
            let pass_threshold = params
                .get("pass_threshold")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.5);
            match state.eval_runner.calibrate_judge(score_name, pass_threshold) {
                Ok(cal) => jsonrpc_ok(id, cal),
                Err(msg) => jsonrpc_err(id, -32603, msg, None),
            }
        }
        (ClientRole::Control, "eval.score_config.create") => {
            let input: ScoreConfigInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid score_config params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().create_score_config(&input) };
            match res {
                Ok(cfg) => jsonrpc_ok(id, json!({ "score_config": cfg })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.score_config.list") => {
            let include_archived = params
                .get("include_archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = { state.store.lock().unwrap().list_score_configs(include_archived) };
            match res {
                Ok(configs) => {
                    jsonrpc_ok(id, json!({ "score_configs": configs, "total": configs.len() }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.score_config.archive") => {
            let Some(config_id) = params.get("config_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.config_id", None);
            };
            let archived = params
                .get("archived")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .archive_score_config(config_id, archived)
            };
            match res {
                Ok(cfg) => jsonrpc_ok(id, json!({ "score_config": cfg })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.score.upsert") => {
            let input: ScoreUpsertInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid score params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_score(&input) };
            match res {
                Ok(score) => jsonrpc_ok(id, json!({ "score": score })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.score.list") => {
            let filter = ScoreFilter {
                trace_id: params.get("trace_id").and_then(|v| v.as_str()).map(String::from),
                span_id: params.get("span_id").and_then(|v| v.as_str()).map(String::from),
                session_id: params.get("session_id").and_then(|v| v.as_str()).map(String::from),
                dataset_run_id: params
                    .get("dataset_run_id")
                    .or_else(|| params.get("eval_run_id"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
                dataset_run_item_id: params
                    .get("dataset_run_item_id")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                machine_id: params
                    .get("machine_id")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                name: params.get("name").and_then(|v| v.as_str()).map(String::from),
                source: params.get("source").and_then(|v| v.as_str()).map(String::from),
                config_id: params.get("config_id").and_then(|v| v.as_str()).map(String::from),
                offset: params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                limit: params.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize,
            };
            let res = { state.store.lock().unwrap().list_scores(&filter) };
            match res {
                Ok((scores, total)) => jsonrpc_ok(
                    id,
                    json!({
                        "scores": scores,
                        "total": total,
                        "offset": filter.offset,
                        "limit": filter.limit,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.score.delete") => {
            let Some(score_id) = params.get("score_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.score_id", None);
            };
            let res = { state.store.lock().unwrap().delete_score(score_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "score_id": score_id, "deleted": deleted })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.score.stats") => {
            let filter = ScoreFilter {
                trace_id: params.get("trace_id").and_then(|v| v.as_str()).map(String::from),
                dataset_run_id: params
                    .get("dataset_run_id")
                    .or_else(|| params.get("eval_run_id"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
                machine_id: params
                    .get("machine_id")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                name: params.get("name").and_then(|v| v.as_str()).map(String::from),
                source: params.get("source").and_then(|v| v.as_str()).map(String::from),
                config_id: params.get("config_id").and_then(|v| v.as_str()).map(String::from),
                ..Default::default()
            };
            let res = { state.store.lock().unwrap().compute_score_stats(&filter) };
            match res {
                Ok(stats) => jsonrpc_ok(id, json!({ "stats": stats, "total": stats.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.template.create") => {
            let input: EvalTemplateInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid template params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().create_eval_template(&input) };
            match res {
                Ok(tpl) => jsonrpc_ok(id, json!({ "template": tpl })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.template.list") => {
            let name = params.get("name").and_then(|v| v.as_str());
            let kind = params.get("kind").and_then(|v| v.as_str());
            let res = { state.store.lock().unwrap().list_eval_templates(name, kind) };
            match res {
                Ok(templates) => {
                    jsonrpc_ok(id, json!({ "templates": templates, "total": templates.len() }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.template.get") => {
            let Some(template_id) = params.get("template_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.template_id", None);
            };
            let res = { state.store.lock().unwrap().get_eval_template(template_id) };
            match res {
                Ok(tpl) => jsonrpc_ok(id, json!({ "template": tpl })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.job.create" | "eval.job.update") => {
            let input: EvalJobConfigInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid eval job params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_eval_job(&input) };
            match res {
                Ok(job) => jsonrpc_ok(id, json!({ "job": job })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.job.list") => {
            let active_only = params
                .get("active_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = { state.store.lock().unwrap().list_eval_jobs(active_only) };
            match res {
                Ok(jobs) => jsonrpc_ok(id, json!({ "jobs": jobs, "total": jobs.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.job.delete") => {
            let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.job_id", None);
            };
            let res = { state.store.lock().unwrap().delete_eval_job(job_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "job_id": job_id, "deleted": deleted })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.job.executions") => {
            let job_id = params.get("job_id").and_then(|v| v.as_str());
            let status = params.get("status").and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .list_eval_job_executions(job_id, status, limit)
            };
            match res {
                Ok(executions) => jsonrpc_ok(
                    id,
                    json!({ "executions": executions, "total": executions.len() }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.queue.create") => {
            let input: AnnotationQueueInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid annotation queue params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().create_annotation_queue(&input) };
            match res {
                Ok(queue) => jsonrpc_ok(id, json!({ "queue": queue })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.queue.list") => {
            let res = { state.store.lock().unwrap().list_annotation_queues() };
            match res {
                Ok(queues) => jsonrpc_ok(id, json!({ "queues": queues, "total": queues.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.queue.enqueue") => {
            let Some(queue_id) = params.get("queue_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue_id", None);
            };
            let object_type = params
                .get("object_type")
                .and_then(|v| v.as_str())
                .unwrap_or("trace");
            let Some(object_id) = params.get("object_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.object_id", None);
            };
            let origin_machine_id = params.get("origin_machine_id").and_then(|v| v.as_str());
            let payload = params.get("payload").cloned().unwrap_or_else(|| json!({}));
            let assigned_to = params.get("assigned_to").and_then(|v| v.as_str());
            let res = {
                state.store.lock().unwrap().enqueue_annotation_item(
                    queue_id,
                    object_type,
                    object_id,
                    origin_machine_id,
                    payload,
                    assigned_to,
                )
            };
            match res {
                Ok(item) => jsonrpc_ok(id, json!({ "item": item })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.queue.items") => {
            let Some(queue_id) = params.get("queue_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue_id", None);
            };
            let status = params.get("status").and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .list_annotation_queue_items(queue_id, status, limit)
            };
            match res {
                Ok(items) => jsonrpc_ok(id, json!({ "items": items, "total": items.len() })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.queue.complete") => {
            let Some(queue_id) = params.get("queue_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue_id", None);
            };
            let Some(queue_item_id) = params.get("queue_item_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue_item_id", None);
            };
            let completed_by = params.get("completed_by").and_then(|v| v.as_str());
            let promote_to_dataset_id = params
                .get("promote_to_dataset_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let scores_in: Vec<ScoreUpsertInput> = params
                .get("scores")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            let res = {
                let mut st = state.store.lock().unwrap();
                let mut recorded_score_ids = Vec::new();
                for mut sc in scores_in {
                    if sc.source.is_none() {
                        sc.source = Some("ANNOTATION".to_string());
                    }
                    match st.upsert_score(&sc) {
                        Ok(saved) => recorded_score_ids.push(saved.score_id),
                        Err(e) => {
                            return jsonrpc_err(
                                id,
                                ERR_INVALID_PARAMS,
                                format!("annotation score failed: {e}"),
                                None,
                            );
                        }
                    }
                }
                let completed = st.complete_annotation_item(
                    queue_id,
                    queue_item_id,
                    completed_by,
                    recorded_score_ids,
                    promote_to_dataset_id.clone(),
                );
                if let (Ok(item), Some(ds_id)) = (&completed, &promote_to_dataset_id) {
                    let inp = item.payload["input"]
                        .as_str()
                        .unwrap_or(&item.object_id)
                        .to_string();
                    let _ = st.add_eval_dataset_items(
                        ds_id,
                        &[EvalDatasetItemInput {
                            input: inp,
                            check: item.payload["check_message"].as_str().map(String::from),
                            expected_output: item.payload["expected_output"]
                                .as_str()
                                .map(String::from),
                            actual_output: item.payload["actual_output"]
                                .as_str()
                                .map(String::from),
                            origin_machine_id: Some(item.origin_machine_id.clone()),
                            trace_id: if item.object_type == "trace" {
                                Some(item.object_id.clone())
                            } else {
                                None
                            },
                            metadata: json!({
                                "promoted_from_queue_id": queue_id,
                                "promoted_from_queue_item_id": queue_item_id,
                            }),
                            ..Default::default()
                        }],
                    );
                }
                completed
            };
            match res {
                Ok(item) => jsonrpc_ok(id, json!({ "item": item })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.run.results") => {
            let Some(eval_run_id) = params.get("eval_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.eval_run_id", None);
            };
            let decision = params.get("decision").and_then(|v| v.as_str());
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .list_eval_results(eval_run_id, decision, offset, limit)
            };
            match res {
                Ok((results, total)) => jsonrpc_ok(
                    id,
                    json!({ "results": results, "total": total, "offset": offset, "limit": limit }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.run.cancel") => {
            let Some(eval_run_id) = params.get("eval_run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.eval_run_id", None);
            };
            let cancelled = state.eval_runner.cancel_run(eval_run_id);
            jsonrpc_ok(
                id,
                json!({ "eval_run_id": eval_run_id, "cancelled": cancelled }),
            )
        }
        (ClientRole::Control, "eval.target.create" | "eval.target.upsert") => {
            if is_remote_mesh && json_contains_sandbox_evaluator(&params) {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: remote mesh peers cannot configure sandbox eval targets",
                    None,
                );
            }
            let input: EvalTargetInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid eval target params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_eval_target(&input) };
            match res {
                Ok(target) => jsonrpc_ok(id, json!({ "target": target })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.target.list") => {
            let enabled_only = params
                .get("enabled_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = { state.store.lock().unwrap().list_eval_targets(enabled_only) };
            match res {
                Ok(targets) => jsonrpc_ok(id, json!({ "targets": targets, "total": targets.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.target.get") => {
            let Some(target_id) = params.get("target_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.target_id", None);
            };
            let res = { state.store.lock().unwrap().get_eval_target(target_id) };
            match res {
                Ok(target) => jsonrpc_ok(id, json!({ "target": target })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.target.toggle") => {
            let Some(target_id) = params.get("target_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.target_id", None);
            };
            let Some(enabled) = params.get("enabled").and_then(|v| v.as_bool()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.enabled (boolean)", None);
            };
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .set_eval_target_enabled(target_id, enabled)
            };
            match res {
                Ok(target) => jsonrpc_ok(id, json!({ "target": target })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.target.delete") => {
            let Some(target_id) = params.get("target_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.target_id", None);
            };
            let res = { state.store.lock().unwrap().delete_eval_target(target_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "target_id": target_id, "deleted": deleted })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.flag.list") => {
            let source = params.get("source").and_then(|v| v.as_str());
            let target_id = params.get("target_id").and_then(|v| v.as_str());
            let eval_run_id = params.get("eval_run_id").and_then(|v| v.as_str());
            let acknowledged = params.get("acknowledged").and_then(|v| v.as_bool());
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let (res, unack) = {
                let st = state.store.lock().unwrap();
                let r = st.list_eval_flags(
                    source,
                    target_id,
                    eval_run_id,
                    acknowledged,
                    offset,
                    limit,
                );
                let u = st.count_unacknowledged_eval_flags();
                (r, u)
            };
            match res {
                Ok((flags, total)) => jsonrpc_ok(
                    id,
                    json!({
                        "flags": flags,
                        "total": total,
                        "unacknowledged": unack,
                        "offset": offset,
                        "limit": limit,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.flag.get") => {
            let Some(flag_id) = params.get("flag_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.flag_id", None);
            };
            let res = { state.store.lock().unwrap().get_eval_flag(flag_id) };
            match res {
                Ok(flag) => jsonrpc_ok(id, json!({ "flag": flag })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.flag.resolve") => {
            let Some(flag_id) = params.get("flag_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.flag_id", None);
            };
            let acknowledged = params
                .get("acknowledged")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let resolution_note = params.get("resolution_note").and_then(|v| v.as_str());
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .resolve_eval_flag(flag_id, acknowledged, resolution_note)
            };
            match res {
                Ok(flag) => jsonrpc_ok(id, json!({ "flag": flag })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        (ClientRole::Control, "eval.flag.delete") => {
            let Some(flag_id) = params.get("flag_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.flag_id", None);
            };
            let res = { state.store.lock().unwrap().delete_eval_flag(flag_id) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "flag_id": flag_id, "deleted": deleted })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.flag.to_dataset") => {
            let flag_ids: Option<Vec<String>> = params
                .get("flag_ids")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let target_id = params.get("target_id").and_then(|v| v.as_str());
            let eval_run_id = params.get("eval_run_id").and_then(|v| v.as_str());
            let dataset_id = params.get("dataset_id").and_then(|v| v.as_str());
            let name = params.get("name").and_then(|v| v.as_str());
            let res = {
                state.store.lock().unwrap().export_eval_flags_to_dataset(
                    flag_ids.as_deref(),
                    target_id,
                    eval_run_id,
                    dataset_id,
                    name,
                )
            };
            match res {
                Ok((dataset, exported_items)) => jsonrpc_ok(
                    id,
                    json!({ "dataset": dataset, "exported_items": exported_items }),
                ),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }

        // ── Built-In Embedded Work Queue Service (Zero External Deps, Multi-Machine Ready) ──
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.create") => {
            let mut normalized = params.clone();
            normalize_queue_input_json(&mut normalized);
            let mut input: WorkQueueCreateInput = match serde_json::from_value(normalized) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid queue params: {e}"),
                        None,
                    );
                }
            };
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let mut st = state.store.lock().unwrap();
                let scope = seat_scope_for_adapter(&st, auth_sid);
                let norm_name = match normalize_queue_name(&input.name) {
                    Ok(n) => n,
                    Err(e) => return jsonrpc_err(id, ERR_INVALID_PARAMS, e.to_string(), None),
                };
                let Some(owned_ns) = adapter_owns_exact_seat_namespace(&scope, &norm_name) else {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        format!(
                            "FORBIDDEN_SCOPE: adapter seat '{}' may only create queues in its own namespace (agent:{}:* or seat.{}.*)",
                            scope.seat_id, scope.seat_slug, scope.seat_slug
                        ),
                        None,
                    );
                };
                if input.control_only == Some(true) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters cannot create control_only queues",
                        None,
                    );
                }
                if let Ok(existing_q) = st.get_work_queue(&norm_name) {
                    if existing_q.control_only {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            "FORBIDDEN_SCOPE: adapters cannot modify or downgrade control_only queues",
                            None,
                        );
                    }
                    if !queue_owned_by_scope(&scope, &existing_q) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!(
                                "FORBIDDEN_SCOPE: adapter seat '{}' cannot overwrite queue '{}' owned by another seat",
                                scope.seat_id, existing_q.name
                            ),
                            None,
                        );
                    }
                }
                if let Some(ref dlq) = input.dead_letter_queue
                    && !dlq.trim().is_empty()
                    && adapter_owns_exact_seat_namespace(&scope, dlq).is_none()
                {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapter dead_letter_queue must be in the seat's owned namespace",
                        None,
                    );
                }
                let existing = st.list_work_queues().unwrap_or_default();
                let already_exists = existing.iter().any(|q| q.name == norm_name);
                if !already_exists {
                    let owned_count = existing
                        .iter()
                        .filter(|q| queue_owned_by_scope(&scope, q))
                        .count();
                    if owned_count >= MAX_QUEUES_PER_SEAT {
                        return jsonrpc_err(
                            id,
                            ERR_CONFLICT,
                            format!(
                                "seat '{}' reached maximum queue quota ({MAX_QUEUES_PER_SEAT})",
                                scope.seat_id
                            ),
                            None,
                        );
                    }
                }
                input.name = norm_name;
                input.namespace = Some(owned_ns);
                input.owner_seat_id = Some(auth_sid.clone());
                input.control_only = Some(false);
                match st.create_work_queue(&input) {
                    Ok(queue) => return jsonrpc_ok(id, json!({ "queue": queue })),
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            }
            let res = { state.store.lock().unwrap().create_work_queue(&input) };
            match res {
                Ok(queue) => jsonrpc_ok(id, json!({ "queue": queue })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.list") => {
            let res = {
                let st = state.store.lock().unwrap();
                let scope_opt = match role {
                    ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } => Some(seat_scope_for_adapter(&st, auth_sid)),
                    _ => None,
                };
                match (st.list_work_queues(), st.all_work_queues_stats()) {
                    (Ok(mut queues), Ok(mut stats)) => {
                        if let Some(ref scope) = scope_opt {
                            queues.retain(|q| can_adapter_access_queue_strict(scope, q, false));
                            let allowed: HashSet<String> =
                                queues.iter().map(|q| q.name.clone()).collect();
                            stats.retain(|s| allowed.contains(&s.queue));
                        }
                        Ok((queues, stats))
                    }
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            };
            match res {
                Ok((queues, stats)) => jsonrpc_ok(
                    id,
                    json!({ "queues": queues, "stats": stats, "total": queues.len() }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.get" | "queue.stats") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let res = {
                let st = state.store.lock().unwrap();
                st.get_work_queue(name).and_then(|q| {
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let scope = seat_scope_for_adapter(&st, auth_sid);
                        if !can_adapter_access_queue_strict(&scope, &q, false) {
                            return Err(StorageError::Forbidden(format!(
                                "FORBIDDEN_SCOPE: adapter cannot access queue '{}'",
                                q.name
                            )));
                        }
                    }
                    st.work_queue_stats(name).map(|s| (q, s))
                })
            };
            match res {
                Ok((queue, stats)) => jsonrpc_ok(id, json!({ "queue": queue, "stats": stats })),
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.peek") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .clamp(1, 200) as usize;
            let lane = params.get("lane").and_then(|v| v.as_str());
            let res = {
                let st = state.store.lock().unwrap();
                let cfg = match st.get_work_queue(name) {
                    Ok(c) => c,
                    Err(StorageError::NotFound(msg)) => {
                        return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                    }
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                };
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    if !can_adapter_access_queue_strict(&scope, &cfg, false) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot peek queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.list_work_queue_jobs_in_lane(name, Some("pending"), lane, 0, limit)
            };
            match res {
                Ok((jobs, total)) => jsonrpc_ok(
                    id,
                    json!({ "queue": name, "jobs": jobs, "count": jobs.len(), "total": total }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.pause" | "queue.resume") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let paused = method == "queue.pause";
            let lane = params
                .get("lane")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let cfg = match st.get_work_queue(name) {
                        Ok(c) => c,
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    };
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    if !can_adapter_access_queue_strict(&scope, &cfg, true) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!(
                                "FORBIDDEN_SCOPE: adapter cannot pause/resume queue '{}'",
                                cfg.name
                            ),
                            None,
                        );
                    }
                }
                if let Some(lane_name) = lane {
                    st.set_work_queue_lane_paused(name, lane_name, paused)
                } else {
                    st.set_work_queue_paused(name, paused)
                }
            };
            match res {
                Ok(queue) => {
                    if !paused {
                        state.queue_notify.notify_waiters();
                        state.loop_supervisor.notify_queue_activity();
                    }
                    jsonrpc_ok(id, json!({ "queue": queue }))
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.purge") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let status = params.get("status").and_then(|v| v.as_str());
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let cfg = match st.get_work_queue(name) {
                        Ok(c) => c,
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    };
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    if !can_adapter_access_queue_strict(&scope, &cfg, true) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot purge queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.purge_work_queue(name, status)
            };
            match res {
                Ok(purged) => jsonrpc_ok(id, json!({ "queue": name, "purged": purged })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.delete") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    match st.get_work_queue(name) {
                        Ok(cfg) => {
                            if !can_adapter_access_queue_strict(&scope, &cfg, true) {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!(
                                        "FORBIDDEN_SCOPE: adapter cannot delete queue '{}'",
                                        cfg.name
                                    ),
                                    None,
                                );
                            }
                        }
                        Err(StorageError::NotFound(_)) => {
                            if adapter_owns_exact_seat_namespace(&scope, name).is_none() {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!(
                                        "FORBIDDEN_SCOPE: adapter cannot delete queue '{name}'"
                                    ),
                                    None,
                                );
                            }
                            return jsonrpc_ok(id, json!({ "queue": name, "deleted": false }));
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    }
                }
                st.delete_work_queue(name)
            };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "queue": name, "deleted": deleted })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.push") => {
            let target_machine = params
                .get("target_machine")
                .or_else(|| params.get("machine"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let input: WorkQueuePushInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid queue.push params: {e}"),
                        None,
                    );
                }
            };
            let is_remote = match target_machine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => false,
                Some(t) => {
                    !t.eq_ignore_ascii_case("local")
                        && !t.eq_ignore_ascii_case(&state.local_machine_id)
                }
            };
            if is_remote {
                if is_remote_mesh {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peer cannot relay queue.push to another peer machine",
                        None,
                    );
                }
                if matches!(role, ClientRole::Adapter { .. }) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapter cannot push to remote machine queues",
                        None,
                    );
                }
                let spool = params
                    .get("spool_on_offline")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let target_q = input.queue.clone();
                match state
                    .federation
                    .push_queue_job(target_machine.as_deref(), &target_q, input, spool)
                    .await
                {
                    Ok(outcome) => {
                        if outcome.spooled_offline {
                            state.queue_notify.notify_waiters();
                        }
                        return jsonrpc_ok(
                            id,
                            json!({
                                "outcome": outcome,
                                "job_id": outcome.job_id,
                                "queue": outcome.queue,
                                "target_machine": outcome.target_machine,
                                "spooled_offline": outcome.spooled_offline,
                                "deduplicated": outcome.deduplicated,
                            }),
                        );
                    }
                    Err(msg) => return jsonrpc_err(id, ERR_CONFLICT, msg, None),
                }
            }
            let res = if matches!(role, ClientRole::Control) {
                state
                    .concurrent_store
                    .push_work_queue_job_concurrent(&input)
            } else {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    match st.get_work_queue(&input.queue) {
                        Ok(cfg) => {
                            if !can_adapter_access_queue_strict(&scope, &cfg, false) {
                                Err(StorageError::Forbidden(format!(
                                    "FORBIDDEN_SCOPE: adapter cannot push to queue '{}'",
                                    cfg.name
                                )))
                            } else {
                                st.push_work_queue_job(&input)
                            }
                        }
                        Err(StorageError::NotFound(_)) => {
                            let low = input.queue.trim().to_ascii_lowercase();
                            if (low.starts_with("agent:")
                                || low.starts_with("seat.")
                                || low.starts_with("run:"))
                                && adapter_owns_exact_seat_namespace(&scope, &low).is_none()
                            {
                                Err(StorageError::Forbidden(format!(
                                    "FORBIDDEN_SCOPE: adapter cannot access queue '{}'",
                                    input.queue
                                )))
                            } else {
                                Err(StorageError::NotFound(format!(
                                    "queue '{}' does not exist (adapters cannot auto-create queues)",
                                    input.queue
                                )))
                            }
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    st.push_work_queue_job(&input)
                }
            };
            match res {
                Ok((job, deduplicated)) => {
                    if !deduplicated {
                        state.queue_notify.notify_waiters();
                        state.loop_supervisor.notify_queue_activity();
                    }
                    jsonrpc_ok(id, json!({ "job": job, "deduplicated": deduplicated }))
                }
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::CapacityExceeded(msg)) => {
                    jsonrpc_err(id, ERR_CONFLICT, msg, None)
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.pull") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
                .map(String::from)
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let st = state.store.lock().unwrap();
                let scope = seat_scope_for_adapter(&st, auth_sid);
                match st.get_work_queue(&name) {
                    Ok(cfg) => {
                        if !can_adapter_access_queue_strict(&scope, &cfg, false) {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                format!("FORBIDDEN_SCOPE: adapter cannot pull from queue '{}'", cfg.name),
                                None,
                            );
                        }
                    }
                    Err(StorageError::NotFound(msg)) => {
                        let low = name.trim().to_ascii_lowercase();
                        if (low.starts_with("agent:")
                            || low.starts_with("seat.")
                            || low.starts_with("run:"))
                            && adapter_owns_exact_seat_namespace(&scope, &low).is_none()
                        {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                format!("FORBIDDEN_SCOPE: adapter cannot pull from queue '{name}'"),
                                None,
                            );
                        }
                        return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                    }
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            }
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
            let worker_id = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => auth_sid.clone(),
                _ => params
                    .get("worker")
                    .or_else(|| params.get("worker_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("worker")
                    .to_string(),
            };
            let worker_machine_id = params
                .get("worker_machine_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let lease_ms = params.get("lease_ms").and_then(|v| v.as_u64());
            let wait_ms = params
                .get("wait_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(30_000);
            let mut pull_lanes: Vec<String> = Vec::new();
            if let Some(arr) = params.get("lanes").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        for part in s.split(',') {
                            let t = part.trim();
                            if !t.is_empty() && !pull_lanes.iter().any(|x| x == t) {
                                pull_lanes.push(t.to_string());
                            }
                        }
                    }
                }
            } else if let Some(s) = params.get("lanes").and_then(|v| v.as_str()) {
                for part in s.split(',') {
                    let t = part.trim();
                    if !t.is_empty() && !pull_lanes.iter().any(|x| x == t) {
                        pull_lanes.push(t.to_string());
                    }
                }
            }
            if let Some(s) = params.get("lane").and_then(|v| v.as_str()) {
                for part in s.split(',') {
                    let t = part.trim();
                    if !t.is_empty() && !pull_lanes.iter().any(|x| x == t) {
                        pull_lanes.push(t.to_string());
                    }
                }
            }
            let strategy_opt = params
                .get("strategy")
                .or_else(|| params.get("lane_strategy"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let pull_opts = if !pull_lanes.is_empty() || strategy_opt.is_some() {
                Some(WorkQueuePullOptions {
                    lanes: pull_lanes,
                    strategy: strategy_opt.unwrap_or_else(|| "priority".to_string()),
                })
            } else {
                None
            };

            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
            loop {
                let notified = state.queue_notify.notified();
                let res = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .pull_work_queue_jobs_with_options(
                            &name,
                            limit,
                            &worker_id,
                            worker_machine_id.as_deref(),
                            lease_ms,
                            pull_opts.as_ref(),
                        )
                };
                match res {
                    Ok(jobs) if !jobs.is_empty() || wait_ms == 0 => {
                        return jsonrpc_ok(
                            id,
                            json!({ "queue": name, "jobs": jobs, "count": jobs.len() }),
                        );
                    }
                    Ok(_) => {
                        let now = tokio::time::Instant::now();
                        if now >= deadline {
                            return jsonrpc_ok(id, json!({ "queue": name, "jobs": [], "count": 0 }));
                        }
                        let rem = deadline
                            .saturating_duration_since(now)
                            .min(std::time::Duration::from_millis(250));
                        let _ = tokio::time::timeout(rem, notified).await;
                    }
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.heartbeat") => {
            let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.job_id", None);
            };
            let queue = params.get("queue").and_then(|v| v.as_str());
            let worker = match &*role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.as_str()),
                _ => params
                    .get("worker")
                    .or_else(|| params.get("worker_id"))
                    .and_then(|v| v.as_str()),
            };
            let extend_ms = params.get("extend_ms").and_then(|v| v.as_u64());
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = &*role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let job_q = match queue {
                        Some(q) => q.to_string(),
                        None => match st.get_work_queue_job(None, job_id) {
                            Ok(j) => j.queue,
                            Err(StorageError::NotFound(msg)) => {
                                return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                            }
                            Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                        },
                    };
                    if let Ok(cfg) = st.get_work_queue(&job_q)
                        && !can_adapter_access_queue_strict(&scope, &cfg, false)
                    {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot access queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.heartbeat_work_queue_job(queue, job_id, worker, extend_ms)
            };
            match res {
                Ok(job) => jsonrpc_ok(id, json!({ "job": job })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.ack") => {
            let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.job_id", None);
            };
            let queue = params.get("queue").and_then(|v| v.as_str());
            let worker = match &*role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.as_str()),
                _ => params
                    .get("worker")
                    .or_else(|| params.get("worker_id"))
                    .and_then(|v| v.as_str()),
            };
            let result = params.get("result").cloned();
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = &*role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let job_q = match queue {
                        Some(q) => q.to_string(),
                        None => match st.get_work_queue_job(None, job_id) {
                            Ok(j) => j.queue,
                            Err(StorageError::NotFound(msg)) => {
                                return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                            }
                            Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                        },
                    };
                    if let Ok(cfg) = st.get_work_queue(&job_q)
                        && !can_adapter_access_queue_strict(&scope, &cfg, false)
                    {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot ack jobs in queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.ack_work_queue_job(queue, job_id, worker, result)
            };
            match res {
                Ok(job) => jsonrpc_ok(id, json!({ "job": job })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.nack") => {
            let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.job_id", None);
            };
            let queue = params.get("queue").and_then(|v| v.as_str());
            let worker = match &*role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.as_str()),
                _ => params
                    .get("worker")
                    .or_else(|| params.get("worker_id"))
                    .and_then(|v| v.as_str()),
            };
            let error = params.get("error").and_then(|v| v.as_str());
            let retry_delay_ms = params.get("retry_delay_ms").and_then(|v| v.as_u64());
            let force_dead = params
                .get("dead")
                .or_else(|| params.get("force_dead"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = &*role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let job_q = match queue {
                        Some(q) => q.to_string(),
                        None => match st.get_work_queue_job(None, job_id) {
                            Ok(j) => j.queue,
                            Err(StorageError::NotFound(msg)) => {
                                return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                            }
                            Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                        },
                    };
                    if let Ok(cfg) = st.get_work_queue(&job_q)
                        && !can_adapter_access_queue_strict(&scope, &cfg, false)
                    {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot nack jobs in queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.nack_work_queue_job(
                    queue,
                    job_id,
                    worker,
                    error,
                    retry_delay_ms,
                    force_dead,
                )
            };
            match res {
                Ok(job) => {
                    if job.status == "pending" {
                        state.queue_notify.notify_waiters();
                        state.loop_supervisor.notify_queue_activity();
                    }
                    jsonrpc_ok(id, json!({ "job": job }))
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.job.get") => {
            let Some(job_id) = params.get("job_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.job_id", None);
            };
            let queue = params.get("queue").and_then(|v| v.as_str());
            let res = {
                let st = state.store.lock().unwrap();
                st.get_work_queue_job(queue, job_id).and_then(|job| {
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let scope = seat_scope_for_adapter(&st, auth_sid);
                        if let Ok(cfg) = st.get_work_queue(&job.queue)
                            && !can_adapter_access_queue_strict(&scope, &cfg, false)
                        {
                            return Err(StorageError::Forbidden(format!(
                                "FORBIDDEN_SCOPE: adapter cannot access queue '{}'",
                                cfg.name
                            )));
                        }
                    }
                    Ok(job)
                })
            };
            match res {
                Ok(job) => jsonrpc_ok(id, json!({ "job": job })),
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.job.list") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let status = params.get("status").and_then(|v| v.as_str());
            let lane = params.get("lane").and_then(|v| v.as_str());
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let res = {
                let st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let cfg = match st.get_work_queue(name) {
                        Ok(c) => c,
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    };
                    if !can_adapter_access_queue_strict(&scope, &cfg, false) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot list jobs in queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.list_work_queue_jobs_in_lane(name, status, lane, offset, limit)
            };
            match res {
                Ok((jobs, total)) => jsonrpc_ok(
                    id,
                    json!({ "queue": name, "jobs": jobs, "total": total, "offset": offset, "limit": limit }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "queue.dlq.list") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let res = {
                let st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let cfg = match st.get_work_queue(name) {
                        Ok(c) => c,
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    };
                    if !can_adapter_access_queue_strict(&scope, &cfg, false) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot list DLQ for queue '{}'", cfg.name),
                            None,
                        );
                    }
                }
                st.list_work_queue_jobs(name, Some("dead"), offset, limit)
            };
            match res {
                Ok((jobs, total)) => jsonrpc_ok(
                    id,
                    json!({ "queue": name, "jobs": jobs, "total": total, "offset": offset, "limit": limit }),
                ),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "queue.dlq.replay") => {
            let Some(name) = params
                .get("queue")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.queue", None);
            };
            let job_id = params.get("job_id").and_then(|v| v.as_str());
            let res = { state.store.lock().unwrap().replay_work_queue_dlq(name, job_id) };
            match res {
                Ok(replayed) => {
                    if replayed > 0 {
                        state.queue_notify.notify_waiters();
                        state.loop_supervisor.notify_queue_activity();
                    }
                    jsonrpc_ok(id, json!({ "queue": name, "replayed": replayed }))
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "queue.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_queue_overview(
                state.store.clone(),
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Write-Only Encrypted Secret Vault (ChaCha20-Poly1305 AEAD, Host-Control ONLY) ──
        (ClientRole::Control, "vault.set") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let secret_bytes = if let Some(b64) = params.get("value_b64").and_then(|v| v.as_str()) {
                match lattice_runtime::api_adapter::b64_decode(b64) {
                    Ok(raw) => Zeroizing::new(raw),
                    Err(e) => {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            format!("invalid value_b64: {e}"),
                            None,
                        );
                    }
                }
            } else if let Some(val) = params.get("value").and_then(|v| v.as_str()) {
                Zeroizing::new(val.as_bytes().to_vec())
            } else {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "missing params.value or params.value_b64",
                    None,
                );
            };
            let input = VaultSecretWriteInput {
                name: name.to_string(),
                kind: params.get("kind").and_then(|v| v.as_str()).map(String::from),
                description: params
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                secret_bytes,
            };
            let res = { state.store.lock().unwrap().vault_set_secret(&input) };
            match res {
                Ok(meta) => jsonrpc_ok(id, json!({ "secret": meta, "write_only": true })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "vault.list") => {
            let res = { state.store.lock().unwrap().vault_list_secrets() };
            match res {
                Ok(secrets) => jsonrpc_ok(
                    id,
                    json!({ "secrets": secrets, "total": secrets.len(), "write_only": true }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "vault.meta") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = { state.store.lock().unwrap().vault_get_secret_meta(name) };
            match res {
                Ok(meta) => jsonrpc_ok(id, json!({ "secret": meta, "write_only": true })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (
            ClientRole::Control | ClientRole::Adapter { .. },
            "vault.get" | "vault.decrypt" | "vault.read" | "vault.export",
        ) => jsonrpc_err(
            id,
            ERR_FORBIDDEN_SCOPE,
            "Vault is strictly write-only: secret values are encrypted at rest and cannot be retrieved or decrypted via RPC or CLI. Reference secrets by name in an API Adapter instead.",
            None,
        ),
        (ClientRole::Control, "vault.delete") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = { state.store.lock().unwrap().vault_delete_secret(name) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "name": name, "deleted": deleted })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "vault.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "vault",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Multi-Protocol Outbound API Adapter Service (REST / GraphQL / Protobuf + mTLS -> Queue) ──
        (ClientRole::Control, "adapter.create" | "adapter.upsert") => {
            let input: ApiAdapterUpsertInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid adapter params: {e}"),
                        None,
                    );
                }
            };
            let res = { state.store.lock().unwrap().upsert_api_adapter(&input) };
            match res {
                Ok(adapter) => jsonrpc_ok(id, json!({ "adapter": adapter })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "adapter.list") => {
            let res = { state.store.lock().unwrap().list_api_adapters() };
            match res {
                Ok(mut adapters) => {
                    if matches!(role, ClientRole::Adapter { .. }) {
                        adapters.retain(|a| a.allow_adapter_invoke);
                    }
                    jsonrpc_ok(id, json!({ "adapters": adapters, "total": adapters.len() }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "adapter.get") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = { state.store.lock().unwrap().get_api_adapter(name) };
            match res {
                Ok(adapter) => {
                    if matches!(role, ClientRole::Adapter { .. }) && !adapter.allow_adapter_invoke {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!(
                                "FORBIDDEN_SCOPE: adapter '{}' does not permit agent access (allow_adapter_invoke=false)",
                                adapter.name
                            ),
                            None,
                        );
                    }
                    jsonrpc_ok(id, json!({ "adapter": adapter }))
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "adapter.delete") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = { state.store.lock().unwrap().delete_api_adapter(name) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "name": name, "deleted": deleted })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "adapter.invoke") => {
            let Some(name) = params
                .get("name")
                .or_else(|| params.get("adapter_name"))
                .and_then(|v| v.as_str())
                .map(String::from)
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let is_adapter = matches!(role, ClientRole::Adapter { .. });
            if is_adapter {
                let adapter_cfg = { state.store.lock().unwrap().get_api_adapter(&name) };
                match adapter_cfg {
                    Ok(cfg) if !cfg.allow_adapter_invoke => {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!(
                                "FORBIDDEN_SCOPE: adapter '{}' does not permit agent invocation (allow_adapter_invoke=false)",
                                cfg.name
                            ),
                            None,
                        );
                    }
                    Ok(_) => {}
                    Err(StorageError::NotFound(msg)) => {
                        return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                    }
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
                if params
                    .get("target_queue")
                    .or_else(|| params.get("queue"))
                    .and_then(|v| v.as_str())
                    .is_some()
                    || params
                        .get("skip_enqueue")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapters cannot override adapter target_queue or skip_enqueue",
                        None,
                    );
                }
            }
            if is_remote_mesh {
                if params
                    .get("target_queue")
                    .or_else(|| params.get("queue"))
                    .and_then(|v| v.as_str())
                    .is_some()
                    || params
                        .get("skip_enqueue")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peer cannot override adapter target_queue or skip_enqueue",
                        Some(json!({ "policy_key": "queues_expose" })),
                    );
                }
                let queue_check: Result<bool, StorageError> = {
                    let st = state.store.lock().unwrap();
                    let pol = st.get_mesh_policy().unwrap_or_default();
                    st.get_api_adapter(&name).map(|a| {
                        let adapter_has_queue = a
                            .target_queue
                            .as_deref()
                            .is_some_and(|q| !q.trim().is_empty())
                            || !a.routes.is_empty();
                        !adapter_has_queue || pol.queues_expose
                    })
                };
                if matches!(queue_check, Ok(false)) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote adapter invocation that enqueues jobs is disabled by local policy 'queues_expose' (enable locally via: lattice policy set queues_expose on)",
                        Some(json!({ "policy_key": "queues_expose" })),
                    );
                }
            }
            let vars = params
                .get("vars")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let req = AdapterInvokeRequest {
                adapter_name: name,
                vars,
                body: params.get("body").cloned().filter(|v| !v.is_null()),
                body_b64: params
                    .get("body_b64")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                target_queue_override: if is_adapter || is_remote_mesh {
                    None
                } else {
                    params
                        .get("target_queue")
                        .or_else(|| params.get("queue"))
                        .and_then(|v| v.as_str())
                        .map(String::from)
                },
                skip_enqueue: if is_adapter || is_remote_mesh {
                    false
                } else {
                    params
                        .get("skip_enqueue")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                },
                use_cursor: params
                    .get("use_cursor")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                cursor_scope: params
                    .get("cursor_scope")
                    .or_else(|| params.get("scope"))
                    .and_then(|v| v.as_str())
                    .map(String::from),
            };
            match invoke_api_adapter(state.store.clone(), req).await {
                Ok(out) => {
                    let mut forwarded_remote = 0usize;
                    let mut remote_errors: Vec<String> = Vec::new();
                    if is_remote_mesh {
                        if !out.remote_enqueues.is_empty() {
                            remote_errors.push(
                                "FORBIDDEN_SCOPE: remote mesh peer cannot relay adapter enqueues to other peer machines"
                                    .to_string(),
                            );
                        }
                    } else {
                        for intent in &out.remote_enqueues {
                            let push_in = WorkQueuePushInput {
                                queue: intent.queue.clone(),
                                lane: intent.lane.clone(),
                                job_type: Some(intent.job_type.clone()),
                                payload: intent.payload.clone(),
                                priority: intent.priority,
                                delay_ms: None,
                                ttl_ms: None,
                                max_attempts: None,
                                idempotency_key: intent.idempotency_key.clone(),
                                origin_machine_id: None,
                                metadata: json!({
                                    "rule_name": intent.rule_name,
                                    "agent_target": intent.agent_target,
                                    "bundle_id": intent.bundle_id,
                                }),
                            };
                            match state
                                .federation
                                .push_queue_job(Some(&intent.machine), &intent.queue, push_in, true)
                                .await
                            {
                                Ok(_) => forwarded_remote += 1,
                                Err(e) => remote_errors.push(format!(
                                    "{}:{}: {e}",
                                    intent.machine, intent.queue
                                )),
                            }
                        }
                    }
                    if out.enqueued_count > 0 || forwarded_remote > 0 {
                        state.queue_notify.notify_waiters();
                        state.loop_supervisor.notify_queue_activity();
                    }
                    let mut val = serde_json::to_value(out).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = val.as_object_mut()
                        && (forwarded_remote > 0 || !remote_errors.is_empty())
                    {
                        obj.insert("remote_enqueued_count".into(), json!(forwarded_remote));
                        if !remote_errors.is_empty() {
                            obj.insert("remote_enqueue_errors".into(), json!(remote_errors));
                        }
                    }
                    jsonrpc_ok(id, val)
                }
                Err(msg) => jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "adapter.cursor.get") => {
            let Some(name) = params
                .get("name")
                .or_else(|| params.get("adapter_name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let scope = params
                .get("scope")
                .or_else(|| params.get("scope_key"))
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            let res = {
                let st = state.store.lock().unwrap();
                if matches!(role, ClientRole::Adapter { .. }) {
                    match st.get_api_adapter(name) {
                        Ok(adapter) if !adapter.allow_adapter_invoke => {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                format!(
                                    "FORBIDDEN_SCOPE: adapter '{}' does not permit agent access (allow_adapter_invoke=false)",
                                    adapter.name
                                ),
                                None,
                            );
                        }
                        Ok(_) => {}
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    }
                }
                st.get_adapter_cursor(name, scope)
            };
            match res {
                Ok(cursor) => jsonrpc_ok(
                    id,
                    json!({ "adapter": name, "scope": scope, "cursor": cursor }),
                ),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "adapter.cursor.reset") => {
            let Some(name) = params
                .get("name")
                .or_else(|| params.get("adapter_name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let scope = params
                .get("scope")
                .or_else(|| params.get("scope_key"))
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            let res = { state.store.lock().unwrap().reset_adapter_cursor(name, scope) };
            match res {
                Ok(reset) => jsonrpc_ok(
                    id,
                    json!({ "adapter": name, "scope": scope, "reset": reset }),
                ),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "adapter.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "adapter",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Native Automation Loops (queue_consumer / adapter_poll / file_watch / agent_watch) ──
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.create" | "loop.upsert") => {
            let mut input: NativeLoopUpsertInput = match serde_json::from_value(params.clone()) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid loop params: {e}"),
                        None,
                    );
                }
            };
            let data_dir = { state.store.lock().unwrap().data_dir().to_path_buf() };
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    if let Err((code, msg)) =
                        validate_and_scope_adapter_loop(&st, &scope, &mut input, &data_dir, true)
                    {
                        return jsonrpc_err(id, code, msg, None);
                    }
                } else if input.kind.eq_ignore_ascii_case("file_watch")
                    && let Err(msg) =
                        validate_control_file_watch_paths(&input.source.watch_paths, &data_dir)
                {
                    return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                }
                st.upsert_native_loop(&input)
            };
            match res {
                Ok(cfg) => {
                    state.loop_supervisor.notify_config_changed();
                    jsonrpc_ok(id, json!({ "loop": cfg }))
                }
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.list") => {
            let enabled_only = params
                .get("enabled_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let kind_filter = params
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            let res = {
                let st = state.store.lock().unwrap();
                let scope_opt = match role {
                    ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } => Some(seat_scope_for_adapter(&st, auth_sid)),
                    _ => None,
                };
                st.list_native_loops().map(|mut loops| {
                    if enabled_only {
                        loops.retain(|l| l.enabled && !l.paused);
                    }
                    if let Some(ref kf) = kind_filter {
                        loops.retain(|l| l.kind.eq_ignore_ascii_case(kf));
                    }
                    if let Some(ref scope) = scope_opt {
                        loops.retain(|l| can_adapter_access_loop(scope, l));
                    }
                    loops
                })
            };
            match res {
                Ok(loops) => jsonrpc_ok(id, json!({ "loops": loops, "total": loops.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.get") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = {
                let st = state.store.lock().unwrap();
                st.get_native_loop(name).and_then(|cfg| {
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let scope = seat_scope_for_adapter(&st, auth_sid);
                        if !can_adapter_access_loop(&scope, &cfg) {
                            return Err(StorageError::Forbidden(format!(
                                "FORBIDDEN_SCOPE: adapter cannot access loop '{}'",
                                cfg.name
                            )));
                        }
                    }
                    Ok(cfg)
                })
            };
            match res {
                Ok(cfg) => jsonrpc_ok(id, json!({ "loop": cfg })),
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.pause" | "loop.resume") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let paused = method == "loop.pause";
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    let cfg = match st.get_native_loop(name) {
                        Ok(c) => c,
                        Err(StorageError::NotFound(msg)) => {
                            return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    };
                    if !can_adapter_access_loop(&scope, &cfg) {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!(
                                "FORBIDDEN_SCOPE: adapter cannot pause/resume loop '{}'",
                                cfg.name
                            ),
                            None,
                        );
                    }
                }
                st.set_native_loop_paused(name, paused)
            };
            match res {
                Ok(cfg) => {
                    state.loop_supervisor.notify_config_changed();
                    jsonrpc_ok(id, json!({ "loop": cfg }))
                }
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.delete") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = {
                let mut st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    match st.get_native_loop(name) {
                        Ok(cfg) => {
                            if !can_adapter_access_loop(&scope, &cfg) {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!(
                                        "FORBIDDEN_SCOPE: adapter cannot delete loop '{}'",
                                        cfg.name
                                    ),
                                    None,
                                );
                            }
                        }
                        Err(StorageError::NotFound(_)) => {
                            if adapter_owns_exact_seat_namespace(&scope, name).is_none() {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!("FORBIDDEN_SCOPE: adapter cannot delete loop '{name}'"),
                                    None,
                                );
                            }
                            return jsonrpc_ok(id, json!({ "name": name, "deleted": false }));
                        }
                        Err(StorageError::InvalidInput(msg)) => {
                            return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                        }
                        Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    }
                }
                st.delete_native_loop(name)
            };
            match res {
                Ok(deleted) => {
                    state.loop_supervisor.notify_config_changed();
                    jsonrpc_ok(id, json!({ "name": name, "deleted": deleted }))
                }
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.run_now") => {
            let Some(name) = params
                .get("name")
                .and_then(|v| v.as_str())
                .map(String::from)
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let dry_run = params
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let st = state.store.lock().unwrap();
                let scope = seat_scope_for_adapter(&st, auth_sid);
                match st.get_native_loop(&name) {
                    Ok(cfg) if !can_adapter_access_loop(&scope, &cfg) => {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            format!("FORBIDDEN_SCOPE: adapter cannot run loop '{}'", cfg.name),
                            None,
                        );
                    }
                    Ok(_) => {}
                    Err(StorageError::NotFound(msg)) => {
                        return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                    }
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            }
            match state.loop_supervisor.run_loop_once(&name, dry_run).await {
                Ok(res) => jsonrpc_ok(id, res),
                Err(msg) if msg.contains("not found") => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(msg) => jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.logs") => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, 500) as usize;
            let res = {
                let st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    if let Some(n) = name {
                        let cfg = match st.get_native_loop(n) {
                            Ok(c) => c,
                            Err(StorageError::NotFound(msg)) => {
                                return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                            }
                            Err(StorageError::InvalidInput(msg)) => {
                                return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                            }
                            Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                        };
                        if !can_adapter_access_loop(&scope, &cfg) {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                format!(
                                    "FORBIDDEN_SCOPE: adapter cannot view logs for loop '{}'",
                                    cfg.name
                                ),
                                None,
                            );
                        }
                        st.list_loop_run_logs(Some(n), limit)
                    } else {
                        let owned: HashSet<String> = st
                            .list_native_loops()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|l| can_adapter_access_loop(&scope, l))
                            .map(|l| l.name)
                            .collect();
                        st.list_loop_run_logs(None, limit).map(|mut logs| {
                            logs.retain(|lg| owned.contains(&lg.loop_name));
                            logs
                        })
                    }
                } else {
                    st.list_loop_run_logs(name, limit)
                }
            };
            match res {
                Ok(logs) => jsonrpc_ok(id, json!({ "logs": logs, "total": logs.len() })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "loop.status") => {
            let mut st_val = state.loop_supervisor.status().await;
            if let ClientRole::Adapter {
                seat_id: auth_sid, ..
            } = role
            {
                let allowed_loops: HashSet<String> = {
                    let store = state.store.lock().unwrap();
                    let scope = seat_scope_for_adapter(&store, auth_sid);
                    store
                        .list_native_loops()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|l| can_adapter_access_loop(&scope, l))
                        .map(|l| l.name)
                        .collect()
                };
                if let Some(obj) = st_val.as_object_mut() {
                    let filtered: Vec<Value> = obj
                        .get("running_loops")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter(|entry| {
                                    entry
                                        .as_str()
                                        .is_some_and(|name| allowed_loops.contains(name))
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    let count = filtered.len();
                    obj.insert("running_loop_count".to_string(), json!(count));
                    obj.insert("running_loops".to_string(), Value::Array(filtered));
                }
            }
            jsonrpc_ok(id, st_val)
        }
        (ClientRole::Control, "loop.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "loop",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Inbound HTTP Webhooks (Host-Control ONLY) ──
        (ClientRole::Control, "webhook.create" | "webhook.upsert") => {
            let mut normalized = params.clone();
            normalize_webhook_input_json(&mut normalized);
            let input: WebhookUpsertInput = match serde_json::from_value(normalized) {
                Ok(v) => v,
                Err(e) => {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        format!("invalid webhook params: {e}"),
                        None,
                    );
                }
            };
            let res = {
                let mut st = state.store.lock().unwrap();
                let slug = match normalize_webhook_slug(&input.slug) {
                    Ok(s) => s,
                    Err(e) => return jsonrpc_err(id, ERR_INVALID_PARAMS, e.to_string(), None),
                };
                let existing = st.get_webhook(&slug).ok();
                let eff_auth_mode = input
                    .auth_mode
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .or_else(|| existing.as_ref().map(|e| e.auth_mode.clone()))
                    .unwrap_or_else(|| "hmac_sha256".to_string());
                let eff_secret = input
                    .secret_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| existing.as_ref().and_then(|e| e.secret_name.clone()));
                if eff_auth_mode != "none" {
                    let Some(ref sec_name) = eff_secret else {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            format!(
                                "webhook auth_mode '{eff_auth_mode}' requires 'secret_name' referencing an existing Vault secret"
                            ),
                            None,
                        );
                    };
                    if let Err(e) = st.vault_get_secret_meta(sec_name) {
                        return jsonrpc_err(
                            id,
                            ERR_NOT_FOUND,
                            format!(
                                "Vault secret '{sec_name}' referenced by webhook '{slug}' does not exist: {e}"
                            ),
                            None,
                        );
                    }
                }
                st.upsert_webhook(&input)
            };
            match res {
                Ok(webhook) => jsonrpc_ok(id, json!({ "webhook": webhook })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "webhook.list") => {
            let res = { state.store.lock().unwrap().list_webhooks() };
            match res {
                Ok(webhooks) => {
                    jsonrpc_ok(id, json!({ "webhooks": webhooks, "total": webhooks.len() }))
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "webhook.get") => {
            let Some(slug) = params
                .get("slug")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.slug", None);
            };
            let res = { state.store.lock().unwrap().get_webhook(slug) };
            match res {
                Ok(webhook) => jsonrpc_ok(id, json!({ "webhook": webhook })),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "webhook.delete") => {
            let Some(slug) = params
                .get("slug")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.slug", None);
            };
            let res = { state.store.lock().unwrap().delete_webhook(slug) };
            match res {
                Ok(deleted) => jsonrpc_ok(id, json!({ "slug": slug, "deleted": deleted })),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "webhook.test") => {
            let Some(slug) = params
                .get("slug")
                .or_else(|| params.get("name"))
                .and_then(|v| v.as_str())
                .map(String::from)
            else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.slug", None);
            };
            let payload = params.get("payload").cloned().unwrap_or_else(|| json!({}));
            let headers: BTreeMap<String, String> = params
                .get("headers")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let dry_run = params
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let runtime = state
                .webhook_runtime
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| {
                    Arc::new(webhook_server::WebhookRuntime::new(
                        state.store.clone(),
                        state.queue_notify.clone(),
                        state.federation.clone(),
                        "127.0.0.1:0".parse().unwrap(),
                    ))
                });
            match webhook_server::test_webhook_synthetic(&runtime, &slug, payload, headers, dry_run)
                .await
            {
                Ok(v) => jsonrpc_ok(id, v),
                Err(msg) if msg.contains("not found") => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(msg) => jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None),
            }
        }
        (ClientRole::Control, "webhook.status") => {
            let status = state
                .webhook_runtime
                .lock()
                .unwrap()
                .as_ref()
                .map(|rt| serde_json::to_value(rt.status()).unwrap_or_else(|_| json!({})))
                .unwrap_or_else(|| {
                    json!({
                        "enabled": false,
                        "bind_addr": "",
                        "port": 0,
                        "total_received": 0,
                        "total_accepted": 0,
                        "total_rejected": 0,
                    })
                });
            jsonrpc_ok(id, status)
        }
        (ClientRole::Control, "webhook.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "webhook",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Declarative One-Shot Flow Compiler (`flow.*`) ──
        (ClientRole::Control | ClientRole::Adapter { .. }, "flow.apply") => {
            match compile_and_apply_flow(role, params, state) {
                Ok(res) => jsonrpc_ok(id, res),
                Err((code, msg)) => jsonrpc_err(id, code, msg, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "flow.list") => {
            let res = {
                let st = state.store.lock().unwrap();
                let scope_opt = match role {
                    ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } => Some(seat_scope_for_adapter(&st, auth_sid)),
                    _ => None,
                };
                st.list_flow_specs().map(|mut flows| {
                    if let Some(ref scope) = scope_opt {
                        flows.retain(|f| can_adapter_access_flow(scope, f));
                    }
                    flows
                })
            };
            match res {
                Ok(flows) => jsonrpc_ok(id, json!({ "flows": flows, "total": flows.len() })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "flow.get") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let res = {
                let st = state.store.lock().unwrap();
                st.get_flow_spec(name).and_then(|flow| {
                    if let ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } = role
                    {
                        let scope = seat_scope_for_adapter(&st, auth_sid);
                        if !can_adapter_access_flow(&scope, &flow) {
                            return Err(StorageError::Forbidden(format!(
                                "FORBIDDEN_SCOPE: adapter cannot access flow '{}'",
                                flow.name
                            )));
                        }
                    }
                    Ok(flow)
                })
            };
            match res {
                Ok(flow) => jsonrpc_ok(id, json!({ "flow": flow })),
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "flow.delete") => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.name", None);
            };
            let cascade = params
                .get("cascade")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_adapter = matches!(role, ClientRole::Adapter { .. });
            let mut del_loops = Vec::new();
            let mut del_webhooks = Vec::new();
            let mut del_adapters = Vec::new();
            let mut del_queues = Vec::new();

            let res = {
                let mut st = state.store.lock().unwrap();
                let existing_opt = match st.get_flow_spec(name) {
                    Ok(f) => Some(f),
                    Err(StorageError::NotFound(_)) => None,
                    Err(StorageError::InvalidInput(msg)) => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                };
                let adapter_scope_opt = if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let scope = seat_scope_for_adapter(&st, auth_sid);
                    match existing_opt {
                        Some(ref flow) => {
                            if !can_adapter_access_flow(&scope, flow) {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!(
                                        "FORBIDDEN_SCOPE: adapter cannot delete flow '{}'",
                                        flow.name
                                    ),
                                    None,
                                );
                            }
                        }
                        None => {
                            if adapter_owns_exact_seat_namespace(&scope, name).is_none() {
                                return jsonrpc_err(
                                    id,
                                    ERR_FORBIDDEN_SCOPE,
                                    format!("FORBIDDEN_SCOPE: adapter cannot delete flow '{name}'"),
                                    None,
                                );
                            }
                            return jsonrpc_ok(
                                id,
                                json!({ "name": name, "deleted": false, "cascade": cascade }),
                            );
                        }
                    }
                    Some(scope)
                } else {
                    None
                };
                if cascade
                    && let Some(ref flow) = existing_opt
                {
                    // Collect resources still referenced by any OTHER flow so cascade delete
                    // never hijacks or destroys another flow's shared queue/adapter/webhook/loop.
                    let mut other_loops = HashSet::new();
                    let mut other_webhooks = HashSet::new();
                    let mut other_adapters = HashSet::new();
                    let mut other_queues = HashSet::new();
                    for other in st.list_flow_specs().unwrap_or_default() {
                        if other.name == flow.name {
                            continue;
                        }
                        other_loops.extend(other.managed_loops);
                        other_webhooks.extend(other.managed_webhooks);
                        other_adapters.extend(other.managed_adapters);
                        other_queues.extend(other.managed_queues);
                    }
                    for l in &flow.managed_loops {
                        if other_loops.contains(l) {
                            continue;
                        }
                        if let Some(ref scope) = adapter_scope_opt {
                            let Ok(lcfg) = st.get_native_loop(l) else {
                                continue;
                            };
                            if !can_adapter_access_loop(scope, &lcfg) {
                                continue;
                            }
                        }
                        if st.delete_native_loop(l).unwrap_or(false) {
                            del_loops.push(l.clone());
                        }
                    }
                    if !is_adapter {
                        for w in &flow.managed_webhooks {
                            if other_webhooks.contains(w) {
                                continue;
                            }
                            if st.delete_webhook(w).unwrap_or(false) {
                                del_webhooks.push(w.clone());
                            }
                        }
                        for a in &flow.managed_adapters {
                            if other_adapters.contains(a) {
                                continue;
                            }
                            if st.delete_api_adapter(a).unwrap_or(false) {
                                del_adapters.push(a.clone());
                            }
                        }
                    }
                    for q in &flow.managed_queues {
                        if other_queues.contains(q) {
                            continue;
                        }
                        if let Some(ref scope) = adapter_scope_opt {
                            let Ok(qcfg) = st.get_work_queue(q) else {
                                continue;
                            };
                            if !queue_owned_by_scope(scope, &qcfg) {
                                continue;
                            }
                        }
                        if st.delete_work_queue(q).unwrap_or(false) {
                            del_queues.push(q.clone());
                        }
                    }
                }
                st.delete_flow_spec(name)
            };
            match res {
                Ok(deleted) => {
                    if deleted || !del_loops.is_empty() {
                        state.loop_supervisor.notify_config_changed();
                    }
                    jsonrpc_ok(
                        id,
                        json!({
                            "name": name,
                            "deleted": deleted,
                            "cascade": cascade,
                            "deleted_resources": {
                                "loops": del_loops,
                                "webhooks": del_webhooks,
                                "adapters": del_adapters,
                                "queues": del_queues,
                            }
                        }),
                    )
                }
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "flow.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "flow",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // ── Pure-Rust Daemon-Native Live Task DAG Engine (`dag.*`) ──
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.create") => {
            match dag_engine::create_dag(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.set" | "dag.update") => {
            match dag_engine::set_dag_node(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.rework") => {
            match dag_engine::rework_dag_node(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.batch") => {
            match dag_engine::batch_dag_ops(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.status" | "dag.get") => {
            match dag_engine::get_dag_status(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.ready") => {
            match dag_engine::get_dag_status(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(
                    id,
                    json!({
                        "ok": true,
                        "dag_id": v.get("dag_id").cloned().unwrap_or(Value::Null),
                        "name": v.get("name").cloned().unwrap_or(Value::Null),
                        "ready_nodes": v.get("ready_nodes").cloned().unwrap_or_else(|| json!([])),
                    }),
                ),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.path") => {
            match dag_engine::get_dag_status(&state.data_dir, &params) {
                Ok(v) => {
                    let dag_id = v["dag_id"].as_str().unwrap_or("");
                    let p = state.data_dir.join("dags").join(format!("{dag_id}.json"));
                    jsonrpc_ok(
                        id,
                        json!({
                            "ok": true,
                            "dag_id": dag_id,
                            "path": p.display().to_string(),
                            "schema": "lattice.dag/v1",
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.list") => {
            jsonrpc_ok(id, dag_engine::list_dags(&state.data_dir))
        }
        (ClientRole::Control, "dag.reset") => {
            match dag_engine::reset_dag(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.delete") => {
            match dag_engine::delete_dag(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.artifact_attach") => {
            match dag_engine::attach_dag_artifact(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.inspect") => {
            match dag_engine::inspect_dag_node(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "dag.export") => {
            match dag_engine::export_dag(&state.data_dir, &params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "code.diff") => {
            match agent_tools::diff_review(&params).await {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }

        // ── Native Pure-Rust Agent Productivity Tools (fs.write_file, service.probe, code.exec, benchmark.run, msg.broadcast) ──
        (ClientRole::Control, "fs.write_file") => {
            if is_remote_mesh {
                let allowed = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .get_mesh_policy()
                        .unwrap_or_default()
                        .files_write
                };
                if !allowed {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote file write disabled by local policy 'files_write'",
                        Some(json!({ "policy_key": "files_write" })),
                    );
                }
            }
            match agent_tools::fs_write_file(&params) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "service.probe") => {
            match agent_tools::service_probe(&params).await {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "code.exec") => {
            if is_remote_mesh {
                let allowed = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .get_mesh_policy()
                        .unwrap_or_default()
                        .panes_input
                };
                if !allowed {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote code execution disabled by local policy 'panes_input'",
                        Some(json!({ "policy_key": "panes_input" })),
                    );
                }
            }
            match agent_tools::code_exec(&params).await {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "benchmark.run") => {
            if is_remote_mesh {
                let allowed = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .get_mesh_policy()
                        .unwrap_or_default()
                        .panes_input
                };
                if !allowed {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote benchmark execution disabled by local policy 'panes_input'",
                        Some(json!({ "policy_key": "panes_input" })),
                    );
                }
            }
            match agent_tools::benchmark_run(&state.data_dir, &params).await {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "msg.broadcast") => {
            let from_seat = match role {
                ClientRole::Adapter { seat_id, .. } => seat_id.clone(),
                _ => param_nonempty_str(&params, &["from_seat", "from", "_caller_seat_id"])
                    .unwrap_or_else(|| "control".to_string()),
            };
            let Some(text) = param_nonempty_str(&params, &["text", "message", "body"]) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.message or params.text", None);
            };
            let lane = param_nonempty_str(&params, &["lane"]).unwrap_or_else(|| "default".to_string());
            let subject = param_nonempty_str(&params, &["subject"]);
            let doc = session::load_arc(&state.data_dir);
            let mut target_seats: Vec<(String, String)> = Vec::new();
            let mut seen = HashSet::new();

            if let Some(arr) = params.get("targets").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(raw_t) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                        && let Some(rt) = session::resolve_target_for_caller(&doc, Some(&from_seat), raw_t)
                            .or_else(|| session::resolve_target(&doc, raw_t))
                        && seen.insert(rt.seat_id.clone())
                    {
                        let disp = if !rt.pane_name.trim().is_empty() {
                            rt.pane_name
                        } else {
                            rt.seat_id.clone()
                        };
                        target_seats.push((rt.seat_id, disp));
                    }
                }
            } else {
                let scope = params
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or("workspace");
                let ws_filter = params.get("workspace").and_then(|v| v.as_str()).map(str::trim);
                let caller_ws_id = if scope.eq_ignore_ascii_case("all") {
                    None
                } else if let Some(wf) = ws_filter.filter(|s| !s.is_empty()) {
                    doc.workspaces
                        .iter()
                        .find(|w| w.id.eq_ignore_ascii_case(wf) || w.name.eq_ignore_ascii_case(wf))
                        .map(|w| w.id.clone())
                } else {
                    doc.workspaces.iter().find_map(|w| {
                        w.tabs
                            .iter()
                            .any(|t| t.panes.iter().any(|p| p.seat_id.eq_ignore_ascii_case(&from_seat)))
                            .then(|| w.id.clone())
                    })
                };
                for w in &doc.workspaces {
                    if let Some(ref cws) = caller_ws_id
                        && &w.id != cws
                    {
                        continue;
                    }
                    for t in &w.tabs {
                        for p in &t.panes {
                            if p.seat_id.eq_ignore_ascii_case(&from_seat) {
                                continue;
                            }
                            if seen.insert(p.seat_id.clone()) {
                                let disp = if !p.name.trim().is_empty() {
                                    p.name.clone()
                                } else {
                                    p.seat_id.clone()
                                };
                                target_seats.push((p.seat_id.clone(), disp));
                            }
                        }
                    }
                }
            }

            let mut delivered = Vec::new();
            let mut failed = Vec::new();
            for (to_sid, disp) in target_seats {
                let mut payload = json!({
                    "_lane": lane,
                    "_delivery_mode": "mailbox",
                    "_broadcast": true,
                    "_reply_to_seat": from_seat,
                });
                if let Some(ref subj) = subject
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("subject".to_string(), json!(subj));
                }
                let input = AgentMessageEnqueueInput {
                    from_seat: from_seat.clone(),
                    to_machine: None,
                    to_target: to_sid.clone(),
                    correlation_id: None,
                    reply_to: Some(from_seat.clone()),
                    subject: subject.clone(),
                    priority: Some(0),
                    max_attempts: Some(3),
                    deliver_when_idle: false,
                    wake_agent: true,
                    delay_ms: None,
                    ttl_ms: Some(3_600_000),
                    idempotency_key: None,
                    text: text.clone(),
                    payload,
                };
                let enq = state
                    .concurrent_store
                    .enqueue_agent_message_concurrent(&input, is_remote_mesh);
                match enq {
                    Ok((msg, _)) => {
                        let seq = state.mailbox_hub.notify_seat(&msg.to_target);
                        delivered.push(json!({ "seat_id": to_sid, "name": disp, "msg_id": msg.msg_id, "inbox_seq": seq }));
                    }
                    Err(e) => {
                        failed.push(json!({ "seat_id": to_sid, "name": disp, "error": e.to_string() }));
                    }
                }
            }
            jsonrpc_ok(
                id,
                json!({
                    "ok": failed.is_empty(),
                    "sent": delivered.len(),
                    "failed_count": failed.len(),
                    "lane": lane,
                    "delivered_to": delivered,
                    "failed": failed,
                }),
            )
        }

        // ── Unified Durable Queued Agent Messaging (`msg.*` + native `agent.*` parity on control.sock) ──
        (
            ClientRole::Control | ClientRole::Adapter { .. },
            "msg.send" | "agent.tell" | "session.pane.tell" | "agent.ask" | "session.pane.ask",
        ) => {
            let is_ask = matches!(method, "agent.ask" | "session.pane.ask");
            let is_agent_alias = matches!(
                method,
                "agent.tell" | "session.pane.tell" | "agent.ask" | "session.pane.ask"
            );
            let Some(raw_to_target) =
                param_nonempty_str(&params, &["to_target", "to_seat", "to", "target"])
            else {
                return jsonrpc_err(
                    id,
                    ERR_INVALID_PARAMS,
                    "missing params.to_seat, params.to_target, or params.target",
                    None,
                );
            };
            let mut to_machine = params
                .get("to_machine")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let mut to_target = raw_to_target.clone();
            if to_machine.is_none()
                && let Some((lhs, rhs)) = raw_to_target.rsplit_once('@')
                && !lhs.trim().is_empty()
                && !rhs.trim().is_empty()
                && !rhs.contains(':')
                && !rhs.contains(' ')
            {
                to_target = lhs.trim().to_string();
                to_machine = Some(rhs.trim().to_string());
            }
            let from_seat = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => {
                    if let Some(req_from) = params
                        .get("from_seat")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && !seat_id_matches(Some(auth_sid), req_from)
                    {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            "FORBIDDEN_SCOPE: adapter cannot spoof from_seat of another seat",
                            None,
                        );
                    }
                    // Resolve short same-run sibling role aliases (e.g. `reviewer` -> `run_<id>:reviewer`)
                    // while preserving strict C1 confinement (`validate_adapter_msg_target` still rejects
                    // orchestrator:main, raw host panes, and seats from other runs!).
                    if !to_target.contains(':')
                        && let Some(active_hit) =
                            state.engine.resolve_active_seat(&to_target, Some(auth_sid))
                        && let Some((auth_run, _)) = auth_sid.split_once(':')
                        && active_hit.run_id == auth_run
                    {
                        to_target = active_hit.seat_id;
                    }
                    // C1: Strictly confine ClientRole::Adapter msg.send targets: reject raw host
                    // panes, orchestrator:main, and seats from a different bundle run.
                    let target_check = {
                        let st = state.store.lock().unwrap();
                        let data_dir = st.data_dir().to_path_buf();
                        validate_adapter_msg_target(&st, &data_dir, auth_sid, &to_target)
                    };
                    if let Err(reason) = target_check {
                        return jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, reason, None);
                    }
                    if let Some(rts) = params
                        .get("reply_to_seat")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && rts != auth_sid
                    {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            "FORBIDDEN_SCOPE: adapter reply_to_seat must match authenticated seat_id",
                            None,
                        );
                    }
                    auth_sid.clone()
                }
                _ => param_nonempty_str(&params, &["from_seat", "from", "_caller_seat_id"])
                    .unwrap_or_else(|| "control".to_string()),
            };
            let is_remote = match to_machine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => false,
                Some(t) => {
                    !t.eq_ignore_ascii_case("local")
                        && !t.eq_ignore_ascii_case(&state.local_machine_id)
                }
            };
            let mut resolved_display_name: Option<String> = None;
            if !is_remote && matches!(role, ClientRole::Control) {
                let doc = session::load_arc(&state.data_dir);
                let caller_hint = if from_seat != "control" {
                    Some(from_seat.as_str())
                } else {
                    None
                };
                if let Some(res_target) =
                    session::resolve_target_for_caller(&doc, caller_hint, &to_target)
                        .or_else(|| session::resolve_target(&doc, &to_target))
                {
                    resolved_display_name = Some(if !res_target.pane_name.trim().is_empty() {
                        res_target.pane_name.clone()
                    } else if !res_target.tab_name.trim().is_empty() {
                        res_target.tab_name.clone()
                    } else {
                        res_target.seat_id.clone()
                    });
                    to_target = res_target.seat_id;
                } else if let Some((vsid, vname)) = state.virtual_agents.read().ok().and_then(|va| {
                    let t_l = to_target.to_ascii_lowercase();
                    va.get(&to_target)
                        .or_else(|| {
                            va.values().find(|r| {
                                r.name.eq_ignore_ascii_case(&to_target)
                                    || r.seat_id.eq_ignore_ascii_case(&to_target)
                            })
                        })
                        .or_else(|| {
                            let stripped = t_l
                                .strip_prefix("oc-")
                                .or_else(|| t_l.strip_prefix("agent-"))
                                .or_else(|| t_l.strip_prefix("claude-"))
                                .or_else(|| t_l.strip_prefix("codex-"))
                                .unwrap_or(&t_l);
                            va.values().find(|r| {
                                !r.seat_id.eq_ignore_ascii_case(&from_seat)
                                    && (r.name.eq_ignore_ascii_case(stripped)
                                        || r.name
                                            .to_ascii_lowercase()
                                            .ends_with(&format!("-{t_l}")))
                            })
                        })
                        .map(|r| (r.seat_id.clone(), r.name.clone()))
                }) {
                    resolved_display_name = Some(vname);
                    to_target = vsid;
                } else if to_target.eq_ignore_ascii_case("orchestrator")
                    || to_target.eq_ignore_ascii_case("orchestrator:main")
                {
                    resolved_display_name = Some("Orchestrator".to_string());
                    to_target = "orchestrator:main".to_string();
                } else if let Some(active_seat) =
                    state.engine.resolve_active_seat(&to_target, caller_hint)
                {
                    resolved_display_name = Some(active_seat.seat_key().to_string());
                    to_target = active_seat.seat_id;
                } else if (is_agent_alias
                    || params
                        .get("strict_target")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false))
                    && !state.pty.is_alive(&to_target)
                    && !state.mailbox_hub.is_native_consumer(&to_target)
                {
                    let caller_ws_id = caller_hint.and_then(|cs| {
                        doc.workspaces.iter().find_map(|w| {
                            w.tabs
                                .iter()
                                .any(|t| {
                                    t.panes.iter().any(|p| p.seat_id.eq_ignore_ascii_case(cs))
                                })
                                .then(|| w.id.clone())
                        })
                    });
                    let mut live_peers: Vec<String> = doc
                        .workspaces
                        .iter()
                        .flat_map(|w| {
                            w.tabs
                                .iter()
                                .flat_map(move |t| t.panes.iter().map(move |p| (w, t, p)))
                        })
                        .filter(|(_, _, p)| p.seat_id != from_seat)
                        .filter(|(w, _, _)| {
                            caller_ws_id
                                .as_deref()
                                .is_none_or(|cws| w.id == cws)
                        })
                        .map(|(w, t, p)| {
                            let label = if !p.name.trim().is_empty() {
                                p.name.trim()
                            } else if !t.name.trim().is_empty() {
                                t.name.trim()
                            } else {
                                p.seat_id.as_str()
                            };
                            format!("{label} ({}, ws={})", p.seat_id, w.name)
                        })
                        .collect();
                    for seat in state.engine.active_seats_snapshot() {
                        if !seat.seat_id.eq_ignore_ascii_case(&from_seat) {
                            live_peers.push(format!(
                                "{} ({}, seat run={})",
                                seat.role, seat.seat_id, seat.run_id
                            ));
                        }
                    }
                    if live_peers.is_empty() {
                        live_peers = doc
                            .workspaces
                            .iter()
                            .flat_map(|w| {
                                w.tabs
                                    .iter()
                                    .flat_map(move |t| t.panes.iter().map(move |p| (w, t, p)))
                            })
                            .filter(|(_, _, p)| p.seat_id != from_seat)
                            .map(|(w, t, p)| {
                                let label = if !p.name.trim().is_empty() {
                                    p.name.trim()
                                } else if !t.name.trim().is_empty() {
                                    t.name.trim()
                                } else {
                                    p.seat_id.as_str()
                                };
                                format!("{label} ({}, ws={})", p.seat_id, w.name)
                            })
                            .collect();
                    }
                    return jsonrpc_err(
                        id,
                        ERR_NOT_FOUND,
                        format!(
                            "Unknown recipient '{to_target}'. Online teammates: [{}]",
                            live_peers.join(", ")
                        ),
                        Some(json!({ "live_peers": live_peers })),
                    );
                }
            }
            // Preserve exact message bytes (including leading indentation & trailing `\r\n`)!
            let mut text = params
                .get("text")
                .or_else(|| params.get("message"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_default();
            let mut payload = params.get("payload").cloned().unwrap_or(Value::Null);
            if let Some(body) = params.get("body") {
                match body {
                    Value::String(s) => {
                        if text.is_empty() {
                            text = s.clone();
                        }
                    }
                    Value::Null => {}
                    other => {
                        if payload.is_null() {
                            payload = other.clone();
                        }
                    }
                }
            }
            let delivery_mode = params
                .get("delivery_mode")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| {
                    if is_agent_alias
                        || params
                            .get("no_pty_inject")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    {
                        Some("mailbox".to_string())
                    } else {
                        None
                    }
                });
            if let Some(ref mode) = delivery_mode {
                if payload.is_null() {
                    payload = json!({ "_delivery_mode": mode });
                } else if let Some(obj) = payload.as_object_mut() {
                    obj.insert("_delivery_mode".to_string(), json!(mode));
                }
            }
            let no_reply_needed = params
                .get("no_reply_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || params
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "ack" | "final" | "fyi"));
            if no_reply_needed {
                if payload.is_null() {
                    payload = json!({ "_no_reply_needed": true });
                } else if let Some(obj) = payload.as_object_mut() {
                    obj.insert("_no_reply_needed".to_string(), json!(true));
                }
            }
            let reply_to_seat = params
                .get("reply_to_seat")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let reply_to = params
                .get("reply_to")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| reply_to_seat.clone());
            if let Some(ref rts) = reply_to_seat {
                if payload.is_null() {
                    payload = json!({ "_reply_to_seat": rts });
                } else if let Some(obj) = payload.as_object_mut() {
                    obj.entry("_reply_to_seat".to_string())
                        .or_insert_with(|| json!(rts));
                }
            }

            let correlation_id = params
                .get("correlation_id")
                .or_else(|| params.get("thread_id"))
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    if is_ask {
                        Some(format!("ask_{}", Uuid::new_v4().simple()))
                    } else {
                        None
                    }
                });
            let lane = normalize_msg_lane(
                params.get("lane").and_then(|v| v.as_str()),
                correlation_id.as_deref(),
                &from_seat,
            );
            if payload.is_null() {
                payload = json!({ "_lane": lane });
            } else if let Some(obj) = payload.as_object_mut() {
                obj.insert("_lane".to_string(), json!(lane));
            }

            let input = AgentMessageEnqueueInput {
                from_seat: from_seat.clone(),
                to_machine: to_machine.clone(),
                to_target: to_target.clone(),
                correlation_id,
                reply_to,
                subject: params
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                priority: params
                    .get("priority")
                    .and_then(|v| v.as_i64())
                    .and_then(|p| i32::try_from(p).ok()),
                max_attempts: params
                    .get("max_attempts")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok()),
                deliver_when_idle: params
                    .get("deliver_when_idle")
                    .or_else(|| params.get("require_idle"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                wake_agent: params
                    .get("wake_agent")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!no_reply_needed),
                delay_ms: params.get("delay_ms").and_then(|v| v.as_u64()),
                ttl_ms: params.get("ttl_ms").and_then(|v| v.as_u64()),
                idempotency_key: params
                    .get("idempotency_key")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                text,
                payload,
            };

            if is_remote {
                if is_remote_mesh {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peer cannot relay msg.send to another peer machine",
                        None,
                    );
                }
                if matches!(role, ClientRole::Adapter { .. }) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapter cannot send messages to remote machines",
                        None,
                    );
                }
                let remote_target = to_machine.as_deref().unwrap_or("");
                // Stamp `_origin_machine` so the remote recipient's `msg.reply` automatically routes back!
                let mut stamped_input = input;
                if stamped_input.payload.is_null() {
                    stamped_input.payload = json!({ "_origin_machine": state.local_machine_id });
                } else if let Some(obj) = stamped_input.payload.as_object_mut() {
                    obj.entry("_origin_machine".to_string())
                        .or_insert_with(|| json!(state.local_machine_id));
                }
                let mut fwd = serde_json::to_value(&stamped_input).unwrap_or_else(|_| json!({}));
                if let Some(obj) = fwd.as_object_mut() {
                    obj.remove("to_machine");
                }
                match state
                    .federation
                    .send_remote_agent_message(remote_target, fwd)
                    .await
                {
                    Ok(resp) => {
                        return jsonrpc_ok(
                            id,
                            json!({
                                "forwarded": true,
                                "to_machine": remote_target,
                                "remote_response": resp,
                            }),
                        );
                    }
                    Err(e) => {
                        return jsonrpc_err(
                            id,
                            ERR_CONFLICT,
                            format!("failed to deliver remote agent message to '{remote_target}': {e}"),
                            None,
                        );
                    }
                }
            }

            let enforce_limit = matches!(role, ClientRole::Adapter { .. });
            let res = if !enforce_limit && input.idempotency_key.is_none() {
                // Lock-free concurrent Fjall WAL commit (zero Mutex<Storage> contention!)
                state
                    .concurrent_store
                    .enqueue_agent_message_concurrent(&input, is_remote_mesh)
            } else {
                state
                    .store
                    .lock()
                    .unwrap()
                    .enqueue_agent_message_with_origin(&input, enforce_limit, is_remote_mesh)
            };
            match res {
                Ok((msg, deduplicated)) => {
                    let inbox_seq = if !deduplicated {
                        let seq = state.mailbox_hub.notify_seat(&msg.to_target);
                        state.loop_supervisor.notify_queue_activity();
                        seq
                    } else {
                        state.mailbox_hub.inbox_seq(&msg.to_target)
                    };
                    let recipient_waiting = state.mailbox_hub.has_active_waiter(&msg.to_target);
                    let recipient_mcp = state.mailbox_hub.is_mcp_online(&msg.to_target);
                    let recipient_native = state.mailbox_hub.is_native_consumer(&msg.to_target);
                    let recipient_alive = state.pty.is_alive(&msg.to_target);
                    let recipient_status = if recipient_waiting {
                        "waiting_for_message"
                    } else if recipient_mcp == Some(true) {
                        "online_mailbox"
                    } else if recipient_mcp == Some(false) {
                        "offline_disconnected"
                    } else if recipient_native {
                        "online_mailbox"
                    } else if recipient_alive {
                        "online_pty"
                    } else {
                        "offline_queued"
                    };
                    let wakeup_method = if recipient_waiting {
                        "instant_notify"
                    } else if msg.wake_agent && recipient_alive {
                        "mailbox_with_idle_nudge"
                    } else if recipient_native {
                        "mailbox_hook"
                    } else {
                        "queued"
                    };
                    let (sender_unread, sender_unread_lanes) = if from_seat != "control" {
                        let from_slug = lattice_storage::canonical_seat_slug(&from_seat);
                        // O(1) lock-free unread counter (avoids synchronous Fjall inbox scan on every send!)
                        let fast_cnt = state
                            .pending_msg_counts
                            .read()
                            .ok()
                            .and_then(|m| m.get(&from_slug).copied())
                            .unwrap_or(0);
                        (fast_cnt, Vec::<String>::new())
                    } else {
                        (0, Vec::new())
                    };
                    if is_ask && from_seat != "control" {
                        // Event-driven zero-PTY wait for the correlated reply on `correlation_id`!
                        let ask_corr = msg.correlation_id.clone().unwrap_or_else(|| msg.msg_id.clone());
                        let ask_timeout_ms = params
                            .get("timeout_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(30_000)
                            .clamp(100, 120_000);
                        let ask_started = std::time::Instant::now();
                        let ask_deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_millis(ask_timeout_ms);
                        let waiter = state.mailbox_hub.register_waiter(&from_seat);
                        let notify = waiter.notify_handle();
                        let presence_notify = state.mailbox_hub.presence_notify();
                        let mut reply_msg: Option<lattice_storage::QueuedAgentMessage> = None;
                        let mut mutual_msg: Option<lattice_storage::QueuedAgentMessage> = None;
                        loop {
                            let nf = notify.notified();
                            tokio::pin!(nf);
                            nf.as_mut().enable();
                            let pf = presence_notify.notified();
                            tokio::pin!(pf);
                            pf.as_mut().enable();
                            {
                                let mut st = state.store.lock().unwrap();
                                if let Ok(pending) =
                                    st.list_agent_inbox_messages(&from_seat, Some("pending"), 100)
                                {
                                    if let Some(hit) = pending.iter().find(|m| {
                                        m.correlation_id.as_deref() == Some(ask_corr.as_str())
                                            || m.reply_to.as_deref() == Some(msg.msg_id.as_str())
                                    }) {
                                        let acked = st
                                            .ack_agent_message(
                                                &hit.msg_id,
                                                Some(&from_seat),
                                                Some(json!({ "read_via": "agent.ask" })),
                                            )
                                            .unwrap_or_else(|_| hit.clone());
                                        reply_msg = Some(acked);
                                        break;
                                    }
                                    // Mutual-Ask Deadlock Breaker:
                                    // If `msg.to_target` simultaneously sent us an unread message while
                                    // we are waiting on them (e.g. A asks B while B asks A), break the
                                    // deadlock immediately (<1ms) and surface their inbound message!
                                    if let Some(peer_in) = pending.iter().find(|m| {
                                        m.from_seat.eq_ignore_ascii_case(&msg.to_target)
                                            || seat_id_matches(Some(&m.from_seat), &msg.to_target)
                                    }) {
                                        let acked = st
                                            .ack_agent_message(
                                                &peer_in.msg_id,
                                                Some(&from_seat),
                                                Some(json!({ "read_via": "agent.ask.mutual_deadlock_break" })),
                                            )
                                            .unwrap_or_else(|_| peer_in.clone());
                                        mutual_msg = Some(acked);
                                        break;
                                    }
                                }
                            }
                            if state.mailbox_hub.is_mcp_online(&msg.to_target) == Some(false)
                                || tokio::time::Instant::now() >= ask_deadline
                            {
                                break;
                            }
                            tokio::select! {
                                _ = &mut nf => {}
                                _ = &mut pf => {}
                                _ = tokio::time::sleep_until(ask_deadline) => { break; }
                            }
                        }
                        if let Some(rm) = reply_msg {
                            return jsonrpc_ok(
                                id,
                                json!({
                                    "ok": true,
                                    "msg_id": msg.msg_id,
                                    "reply_msg_id": rm.msg_id,
                                    "reply": rm.text,
                                    "text": rm.text,
                                    "from": resolved_display_name.unwrap_or_else(|| msg.to_target.clone()),
                                    "lane": lane,
                                    "thread_id": ask_corr,
                                    "duration_ms": ask_started.elapsed().as_millis() as u64,
                                    "via": "native_mailbox",
                                }),
                            );
                        }
                        if let Some(mm) = mutual_msg {
                            return jsonrpc_ok(
                                id,
                                json!({
                                    "ok": true,
                                    "mutual_pending": true,
                                    "msg_id": msg.msg_id,
                                    "inbound_msg_id": mm.msg_id,
                                    "inbound_lane": msg_lane_of(&mm),
                                    "reply": mm.text,
                                    "text": mm.text,
                                    "from": resolved_display_name.unwrap_or_else(|| msg.to_target.clone()),
                                    "thread_id": mm.correlation_id.clone().unwrap_or_else(|| mm.msg_id.clone()),
                                    "duration_ms": ask_started.elapsed().as_millis() as u64,
                                    "via": "mutual_deadlock_breaker",
                                    "hint": format!("Peer messaged you concurrently (id={}); reply to '{}' to resolve both sides without deadlock.", mm.msg_id, mm.msg_id),
                                }),
                            );
                        }
                        return jsonrpc_ok(
                            id,
                            json!({
                                "ok": false,
                                "timed_out": true,
                                "msg_id": msg.msg_id,
                                "delivered_to": msg.to_target,
                                "delivered_to_name": resolved_display_name,
                                "thread_id": ask_corr,
                                "duration_ms": ask_started.elapsed().as_millis() as u64,
                                "recipient_status": recipient_status,
                            }),
                        );
                    }
                    jsonrpc_ok(
                        id,
                        json!({
                            "ok": true,
                            "message": msg,
                            "msg_id": msg.msg_id,
                            "lane": lane,
                            "delivered_to": msg.to_target,
                            "delivered_to_name": resolved_display_name,
                            "recipient_status": recipient_status,
                            "deduplicated": deduplicated,
                            "inbox_seq": inbox_seq,
                            "wakeup_method": wakeup_method,
                            "your_unread_count": sender_unread,
                            "your_unread_lanes": sender_unread_lanes,
                        }),
                    )
                }
                Err(StorageError::CapacityExceeded(msg)) => {
                    jsonrpc_err(id, ERR_CONFLICT, msg, None)
                }
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (
            ClientRole::Control | ClientRole::Adapter { .. },
            "msg.inbox" | "agent.inbox" | "session.pane.inbox",
        ) => {
            let requested_owned =
                param_nonempty_str(&params, &["seat_id", "recipient", "target", "_caller_seat_id"]);
            let requested = requested_owned.as_deref();
            let target_seat = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => {
                    if let Some(req) = requested {
                        let auth_slug = canonical_seat_slug(auth_sid);
                        let req_slug = canonical_seat_slug(req);
                        if !seat_id_matches(Some(auth_sid), req)
                            && (auth_slug.is_empty() || auth_slug != req_slug)
                        {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                "FORBIDDEN_SCOPE: adapter may only inspect its own inbox",
                                None,
                            );
                        }
                    }
                    auth_sid.clone()
                }
                _ => match requested {
                    Some(s) => {
                        let doc = session::load_arc(&state.data_dir);
                        session::resolve_target(&doc, s)
                            .map(|r| r.seat_id)
                            .unwrap_or_else(|| s.to_string())
                    }
                    None => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
                    }
                },
            };
            state.mailbox_hub.mark_consumer_active(&target_seat);
            let status = params.get("status").and_then(|v| v.as_str());
            let thread_filter = params
                .get("thread_id")
                .or_else(|| params.get("correlation_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let from_filter = params
                .get("from_seat")
                .or_else(|| params.get("from"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let lane_filter = params
                .get("lane")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let auto_ack = params
                .get("auto_ack")
                .or_else(|| params.get("mark_read"))
                .or_else(|| params.get("clear"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(50)
                .clamp(1, 500) as usize;
            let res = state
                .concurrent_store
                .list_agent_inbox_messages(&target_seat, status, 500)
                .map(|all_msgs| {
                    let mut msgs = all_msgs.clone();
                    if let Some(lf) = lane_filter {
                        msgs.retain(|m| msg_lane_of(m).eq_ignore_ascii_case(lf));
                    }
                    if let Some(tf) = thread_filter {
                        msgs.retain(|m| {
                            m.correlation_id.as_deref() == Some(tf) || m.msg_id == tf
                        });
                    }
                    if let Some(ff) = from_filter {
                        msgs.retain(|m| {
                            m.from_seat.eq_ignore_ascii_case(ff)
                                || seat_id_matches(Some(&m.from_seat), ff)
                        });
                    }
                    let (mut ordered, lanes_summary) = interleave_messages_by_lane(msgs);
                    ordered.truncate(limit);
                    if auto_ack {
                        if let Ok(acked) = state
                            .concurrent_store
                            .ack_agent_messages_batch_concurrent(
                                ordered.clone(),
                                Some(&target_seat),
                                Some(json!({ "read_via": "msg.inbox" })),
                            )
                        {
                            ordered = acked;
                        }
                    }
                    let returned_ids: std::collections::HashSet<String> =
                        ordered.iter().map(|m| m.msg_id.clone()).collect();
                    let pending_all: Vec<_> = all_msgs
                        .into_iter()
                        .filter(|m| m.status == "pending")
                        .collect();
                    let other_lanes_unread = summarize_other_lanes(&pending_all, &returned_ids);
                    (ordered, lanes_summary, other_lanes_unread)
                });
            let name_map = {
                let mut nm = (*session::seat_display_names_cached(&state.data_dir)).clone();
                if let Ok(va) = state.virtual_agents.read() {
                    for (sid, rec) in va.iter() {
                        nm.entry(sid.clone()).or_insert_with(|| rec.name.clone());
                    }
                }
                for seat in state.engine.active_seats_snapshot() {
                    let key = seat.seat_key().to_string();
                    nm.entry(seat.seat_id).or_insert(key);
                }
                nm
            };
            match res {
                Ok((messages, lanes_summary, other_lanes_unread)) => {
                    let enriched: Vec<Value> = messages
                        .iter()
                        .map(|m| enrich_msg_with_names(m, &name_map))
                        .collect();
                    jsonrpc_ok(
                        id,
                        json!({
                            "seat_id": target_seat,
                            "seat_name": name_map.get(&target_seat).cloned().unwrap_or_else(|| target_seat.clone()),
                            "messages": enriched,
                            "total": enriched.len(),
                            "lanes": lanes_summary,
                            "other_lanes_unread": other_lanes_unread,
                            "inbox_seq": state.mailbox_hub.inbox_seq(&target_seat),
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "msg.wait" | "agent.wait") => {
            let requested_owned =
                param_nonempty_str(&params, &["seat_id", "recipient", "target", "_caller_seat_id"]);
            let requested = requested_owned.as_deref();
            let target_seat = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => {
                    if let Some(req) = requested {
                        let auth_slug = canonical_seat_slug(auth_sid);
                        let req_slug = canonical_seat_slug(req);
                        if !seat_id_matches(Some(auth_sid), req)
                            && (auth_slug.is_empty() || auth_slug != req_slug)
                        {
                            return jsonrpc_err(
                                id,
                                ERR_FORBIDDEN_SCOPE,
                                "FORBIDDEN_SCOPE: adapter may only wait on its own inbox",
                                None,
                            );
                        }
                    }
                    auth_sid.clone()
                }
                _ => match requested {
                    Some(s) => {
                        let doc = session::load_arc(&state.data_dir);
                        session::resolve_target(&doc, s)
                            .map(|r| r.seat_id)
                            .unwrap_or_else(|| s.to_string())
                    }
                    None => {
                        return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.seat_id", None);
                    }
                },
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(30_000)
                .clamp(50, 120_000);
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .clamp(1, 100) as usize;
            let min_messages = params
                .get("min_messages")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .clamp(1, limit as u64) as usize;
            let auto_ack = params
                .get("auto_ack")
                .or_else(|| params.get("mark_read"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let thread_filter = params
                .get("thread_id")
                .or_else(|| params.get("correlation_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let from_filter = params
                .get("from_seat")
                .or_else(|| params.get("from"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let lane_filter = params
                .get("lane")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            let started = std::time::Instant::now();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            let waiter = state.mailbox_hub.register_waiter(&target_seat);
            let notify = waiter.notify_handle();
            let presence_notify = state.mailbox_hub.presence_notify();
            let (name_map, from_resolved_seat, ws_peer_seats) = {
                let d = state.store.lock().unwrap().data_dir().to_path_buf();
                let doc = session::load_arc(&d);
                let nm = session::seat_display_names_cached(&d);
                let fr = from_filter.as_deref().and_then(|ff| {
                    session::resolve_target_for_caller(&doc, Some(&target_seat), ff)
                        .map(|r| r.seat_id)
                });
                let caller_ws_peers: Vec<(String, bool)> = doc
                    .workspaces
                    .iter()
                    .find(|w| {
                        w.tabs.iter().any(|t| {
                            t.panes
                                .iter()
                                .any(|p| p.seat_id.eq_ignore_ascii_case(&target_seat))
                        })
                    })
                    .map(|w| {
                        w.tabs
                            .iter()
                            .flat_map(|t| {
                                let t_unnamed = t.name.trim().is_empty() || t.name.trim() == "1";
                                t.panes.iter().map(move |p| {
                                    let named = !p.name.trim().is_empty() || !t_unnamed;
                                    (p.seat_id.clone(), named)
                                })
                            })
                            .filter(|(sid, _)| !sid.eq_ignore_ascii_case(&target_seat))
                            .collect()
                    })
                    .unwrap_or_default();
                (nm, fr, caller_ws_peers)
            };

            loop {
                let notified_fut = notify.notified();
                tokio::pin!(notified_fut);
                notified_fut.as_mut().enable();
                let presence_fut = presence_notify.notified();
                tokio::pin!(presence_fut);
                presence_fut.as_mut().enable();

                let now_reached_deadline = tokio::time::Instant::now() >= deadline;
                let watched_peer_offline = from_resolved_seat
                    .as_deref()
                    .or(from_filter.as_deref())
                    .is_some_and(|s| state.mailbox_hub.is_mcp_online(s) == Some(false));
                let all_peers_offline = from_filter.is_none() && {
                    let mut ever = 0usize;
                    let mut online = 0usize;
                    let mut other_named_alive = 0usize;
                    for (ps, is_named) in &ws_peer_seats {
                        match state.mailbox_hub.is_mcp_online(ps) {
                            Some(true) => {
                                ever += 1;
                                online += 1;
                            }
                            Some(false) => {
                                ever += 1;
                            }
                            None => {
                                if *is_named && state.pty.is_alive(ps) {
                                    other_named_alive += 1;
                                }
                            }
                        }
                    }
                    if let Ok(va) = state.virtual_agents.read() {
                        for sid in va.keys() {
                            if sid.eq_ignore_ascii_case(&target_seat) {
                                continue;
                            }
                            match state.mailbox_hub.is_mcp_online(sid) {
                                Some(true) => {
                                    ever += 1;
                                    online += 1;
                                }
                                Some(false) => {
                                    ever += 1;
                                }
                                None => {
                                    other_named_alive += 1;
                                }
                            }
                        }
                    }
                    ever > 0 && online == 0 && other_named_alive == 0
                };
                let stop_waiting = now_reached_deadline || watched_peer_offline || all_peers_offline;
                let fast_pending_cnt = {
                    let t_slug = lattice_storage::canonical_seat_slug(&target_seat);
                    state
                        .pending_msg_counts
                        .read()
                        .ok()
                        .and_then(|m| m.get(&t_slug).copied())
                        .unwrap_or(0)
                };
                let found = if !stop_waiting && fast_pending_cnt < min_messages {
                    Ok(None)
                } else if stop_waiting && fast_pending_cnt == 0 {
                    Ok(None)
                } else {
                    match state
                        .concurrent_store
                        .list_agent_inbox_messages(&target_seat, Some("pending"), 500)
                    {
                        Ok(all_pending) => {
                            let mut msgs = all_pending.clone();
                            if let Some(ref lf) = lane_filter {
                                msgs.retain(|m| msg_lane_of(m).eq_ignore_ascii_case(lf));
                            }
                            if let Some(ref tf) = thread_filter {
                                msgs.retain(|m| {
                                    m.correlation_id.as_deref() == Some(tf.as_str())
                                        || m.msg_id == *tf
                                });
                            }
                            if let Some(ref ff) = from_filter {
                                msgs.retain(|m| {
                                    m.from_seat.eq_ignore_ascii_case(ff)
                                        || seat_id_matches(Some(&m.from_seat), ff)
                                        || from_resolved_seat.as_deref() == Some(m.from_seat.as_str())
                                        || name_map
                                            .get(&m.from_seat)
                                            .is_some_and(|n| n.eq_ignore_ascii_case(ff))
                                });
                            }
                            let ready = msgs.len() >= min_messages
                                || (stop_waiting && !msgs.is_empty());
                            if !ready {
                                Ok(None)
                            } else {
                                let (mut ordered, lanes_summary) =
                                    interleave_messages_by_lane(msgs);
                                ordered.truncate(limit);
                                if auto_ack {
                                    if let Ok(acked) = state
                                        .concurrent_store
                                        .ack_agent_messages_batch_concurrent(
                                            ordered.clone(),
                                            Some(&target_seat),
                                            Some(json!({ "read_via": "msg.wait" })),
                                        )
                                    {
                                        ordered = acked;
                                    }
                                }
                                let returned_ids: std::collections::HashSet<String> =
                                    ordered.iter().map(|m| m.msg_id.clone()).collect();
                                let other_lanes =
                                    summarize_other_lanes(&all_pending, &returned_ids);
                                Ok(Some((ordered, lanes_summary, other_lanes)))
                            }
                        }
                        Err(e) => Err(e),
                    }
                };
                match found {
                    Ok(Some((msgs, lanes_summary, other_lanes))) => {
                        let fresh_names = session::seat_display_names_cached(&state.data_dir);
                        let enriched: Vec<Value> = msgs
                            .iter()
                            .map(|m| enrich_msg_with_names(m, &fresh_names))
                            .collect();
                        return jsonrpc_ok(
                            id,
                            json!({
                                "seat_id": target_seat,
                                "seat_name": fresh_names.get(&target_seat).cloned().unwrap_or_else(|| target_seat.clone()),
                                "messages": enriched,
                                "count": enriched.len(),
                                "lanes": lanes_summary,
                                "other_lanes_unread": other_lanes,
                                "peer_offline": watched_peer_offline,
                                "all_peers_offline": all_peers_offline,
                                "timed_out": now_reached_deadline && enriched.len() < min_messages,
                                "wait_ms": started.elapsed().as_millis() as u64,
                                "inbox_seq": waiter.current_seq(),
                            }),
                        );
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                    Ok(None) => {}
                }

                if watched_peer_offline || all_peers_offline {
                    let other_lanes = {
                        let st = state.store.lock().unwrap();
                        let all_p = st
                            .list_agent_inbox_messages(&target_seat, Some("pending"), 200)
                            .unwrap_or_default();
                        summarize_other_lanes(&all_p, &std::collections::HashSet::new())
                    };
                    return jsonrpc_ok(
                        id,
                        json!({
                            "seat_id": target_seat,
                            "messages": [],
                            "count": 0,
                            "other_lanes_unread": other_lanes,
                            "peer_offline": watched_peer_offline,
                            "all_peers_offline": all_peers_offline,
                            "timed_out": false,
                            "wait_ms": started.elapsed().as_millis() as u64,
                            "inbox_seq": waiter.current_seq(),
                        }),
                    );
                }

                if now_reached_deadline {
                    let other_lanes = {
                        let st = state.store.lock().unwrap();
                        let all_p = st
                            .list_agent_inbox_messages(&target_seat, Some("pending"), 200)
                            .unwrap_or_default();
                        summarize_other_lanes(&all_p, &std::collections::HashSet::new())
                    };
                    return jsonrpc_ok(
                        id,
                        json!({
                            "seat_id": target_seat,
                            "messages": [],
                            "count": 0,
                            "other_lanes_unread": other_lanes,
                            "peer_offline": false,
                            "all_peers_offline": false,
                            "timed_out": true,
                            "wait_ms": started.elapsed().as_millis() as u64,
                            "inbox_seq": waiter.current_seq(),
                        }),
                    );
                }

                tokio::select! {
                    _ = &mut notified_fut => {}
                    _ = &mut presence_fut => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
        }
        (
            ClientRole::Control | ClientRole::Adapter { .. },
            "msg.peers" | "msg.whoami" | "agent.whoami" | "agent.list" | "agent.roster" | "agent.find",
        ) => {
            let is_whoami = matches!(method, "msg.whoami" | "agent.whoami");
            let find_query = if method == "agent.find" {
                params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let caller_seat: Option<String> = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.clone()),
                _ => param_nonempty_str(&params, &["seat_id", "caller_seat", "_caller_seat_id"]),
            };
            if let Some(ref sid) = caller_seat {
                state.mailbox_hub.mark_consumer_active(sid);
            }
            // Optional semantic role/name claim via `msg.whoami { seat_id, name }`
            // Guard: NEVER clobber an already-named pane or virtual agent with a different agent's
            // name (prevents shared multiplexed servers like `opencode serve` from overwriting `oc-architect`).
            if is_whoami
                && matches!(role, ClientRole::Control)
                && let (Some(sid), Some(new_name)) = (
                    caller_seat.as_deref(),
                    params
                        .get("name")
                        .or_else(|| params.get("role"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                )
            {
                let mut handled_virtual = false;
                if let Ok(mut va) = state.virtual_agents.write()
                    && let Some(rec) = va.get_mut(sid)
                {
                    if rec.name.is_empty()
                        || rec.name.starts_with("vseat-")
                        || rec.name.eq_ignore_ascii_case(new_name)
                    {
                        rec.name = new_name.to_string();
                    }
                    rec.last_seen_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    handled_virtual = true;
                }
                if !handled_virtual {
                    let cur_name = session::seat_display_names_cached(&state.data_dir)
                        .get(sid)
                        .cloned()
                        .unwrap_or_default();
                    if session::is_generic_pane_name(&cur_name) || cur_name.eq_ignore_ascii_case(sid) {
                        let _ = session::set_pane_name(&state.data_dir, sid, new_name);
                    }
                }
            }

            let include_self = params
                .get("include_self")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let include_shells = params
                .get("include_shells")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let include_exited = params
                .get("include_exited")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut shell_panes_hidden: usize = 0;
            let mut exited_panes_hidden: usize = 0;
            let local_machine = state.local_machine_id.clone();
            let mut self_entry: Option<Value> = None;
            let mut peers: Vec<Value> = Vec::new();

            let scope = params
                .get("scope")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "workspace".to_string());
            let mut other_workspaces_peers_count: usize = 0;

            match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => {
                    let st = state.store.lock().unwrap();
                    let auth_run = st
                        .get_seat(auth_sid)
                        .ok()
                        .and_then(|v| v["run_id"].as_str().map(String::from))
                        .unwrap_or_default();
                    let run_seats = if !auth_run.is_empty() {
                        st.list_seats(&auth_run).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    for seat in run_seats {
                        let sid = seat["seat_id"].as_str().unwrap_or("").to_string();
                        let seat_status = seat["status"].as_str().unwrap_or("").to_ascii_lowercase();
                        let is_self = sid == *auth_sid;
                        // Never expose completed/expired/failed/cancelled seats to peer lists
                        if !is_self
                            && matches!(
                                seat_status.as_str(),
                                "completed" | "failed" | "crashed" | "cancelled" | "exited" | "shutdown"
                            )
                        {
                            continue;
                        }
                        if !is_self
                            && seat_status == "idle"
                            && !state.engine.is_seat_active(&sid)
                            && !state.pty.is_alive(&sid)
                        {
                            continue;
                        }
                        let role_str = seat["role"].as_str().unwrap_or(&sid);
                        let harness_str = seat["current_harness"].as_str().unwrap_or("");
                        let unread = st
                            .list_agent_inbox_messages(&sid, Some("pending"), 50)
                            .map(|v| v.len())
                            .unwrap_or(0);
                        let entry = json!({
                            "seat_id": sid,
                            "name": role_str,
                            "role": role_str,
                            "kind": "seat",
                            "run_id": auth_run,
                            "harness": harness_str,
                            "state": if seat_status.is_empty() { "active" } else { seat_status.as_str() },
                            "unread_count": unread,
                            "native_mailbox": state.mailbox_hub.is_native_consumer(&sid),
                            "waiting": state.mailbox_hub.has_active_waiter(&sid),
                            "machine": local_machine,
                            "is_self": is_self,
                        });
                        if is_self {
                            self_entry = Some(entry.clone());
                        }
                        if include_self || !is_self {
                            peers.push(entry);
                        }
                    }
                }
                _ => {
                    // Lock-free O(1) fast path: zero Mutex<Storage> lock, zero Fjall scan, zero SessionDoc clone,
                    // AND single-lock batch presence snapshot (eliminates 800+ mutex locks at 400 agents!).
                    let doc = session::load_arc(&state.data_dir);
                    let presence_map = state.mailbox_hub.batch_presence_snapshot();
                    let counts_snapshot: HashMap<String, usize> = state
                        .pending_msg_counts
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let caller_ws_id: Option<String> = caller_seat.as_deref().and_then(|cs| {
                        doc.workspaces.iter().find_map(|w| {
                            w.tabs
                                .iter()
                                .any(|t| {
                                    t.panes.iter().any(|p| p.seat_id.eq_ignore_ascii_case(cs))
                                })
                                .then(|| w.id.clone())
                        })
                    });
                    let all_seat_ids: Vec<&str> = doc
                        .workspaces
                        .iter()
                        .flat_map(|w| w.tabs.iter())
                        .flat_map(|t| t.panes.iter())
                        .map(|p| p.seat_id.as_str())
                        .collect();
                    let pty_snapshots = state.pty.batch_seat_status_snapshots(&all_seat_ids);
                    let now_epoch_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                    let mut all_entries: Vec<(bool, Value)> = Vec::new();
                    let mut seen_sids: std::collections::HashSet<String> = std::collections::HashSet::with_capacity(all_seat_ids.len());
                    for ws in &doc.workspaces {
                        let same_ws = caller_ws_id.as_deref().is_none_or(|cws| ws.id == cws);
                        for tab in &ws.tabs {
                            for pane in &tab.panes {
                                let is_self = caller_seat
                                    .as_deref()
                                    .is_some_and(|c| c.eq_ignore_ascii_case(&pane.seat_id));
                                let (alive, raw_state, last_out_ms) = pty_snapshots
                                    .get(&pane.seat_id)
                                    .map(|(a, o, t)| (*a, o.as_deref(), *t))
                                    .unwrap_or((false, None, 0));
                                let pkey = pane.seat_id.trim().to_ascii_lowercase();
                                let (mcp_online, is_waiting, native_mb) = presence_map
                                    .get(&pkey)
                                    .copied()
                                    .unwrap_or((None, false, false));
                                let is_unnamed_shell = pane.name.trim().is_empty()
                                    && (tab.name.trim().is_empty() || tab.name.trim() == "1")
                                    && matches!(
                                        pane.program.trim().to_ascii_lowercase().as_str(),
                                        "sh" | "bash" | "zsh" | "fish" | "dash" | "pwsh" | "powershell.exe" | "cmd.exe"
                                    )
                                    && !native_mb
                                    && mcp_online.is_none();
                                if !include_shells && !is_self && is_unnamed_shell {
                                    if same_ws {
                                        shell_panes_hidden += 1;
                                    }
                                    continue;
                                }
                                if !include_exited && !is_self && !alive && mcp_online.is_none() {
                                    if same_ws {
                                        exited_panes_hidden += 1;
                                    }
                                    continue;
                                }
                                let is_idle_fast = alive
                                    && raw_state.is_none_or(|s| {
                                        !matches!(
                                            s.trim().to_ascii_lowercase().as_str(),
                                            "working"
                                                | "running"
                                                | "busy"
                                                | "blocked"
                                                | "approval"
                                                | "permission"
                                                | "question"
                                                | "waiting_approval"
                                        )
                                    })
                                    && now_epoch_ms.saturating_sub(last_out_ms) >= 1_000;
                                let status = if mcp_online == Some(false) {
                                    "offline"
                                } else if !alive && mcp_online != Some(true) {
                                    "exited"
                                } else if is_waiting {
                                    "waiting_for_message"
                                } else if mcp_online == Some(true) {
                                    "online"
                                } else if let Some(s) = raw_state {
                                    s
                                } else if is_idle_fast {
                                    "idle"
                                } else {
                                    "working"
                                };
                                let online = matches!(status, "online" | "waiting_for_message" | "idle" | "working");
                                let display_name = if !pane.name.trim().is_empty() {
                                    pane.name.trim().to_string()
                                } else if !tab.name.trim().is_empty() && tab.name != "1" {
                                    tab.name.trim().to_string()
                                } else {
                                    pane.seat_id.clone()
                                };
                                let slug = lattice_storage::canonical_seat_slug(&pane.seat_id);
                                let unread = counts_snapshot.get(&slug).copied().unwrap_or(0);
                                seen_sids.insert(pane.seat_id.clone());
                                let entry = json!({
                                    "seat_id": pane.seat_id,
                                    "name": display_name,
                                    "target": format!("{}:{}:{}", ws.id, tab.id, pane.id),
                                    "workspace_id": ws.id,
                                    "workspace_name": ws.name,
                                    "same_workspace": same_ws,
                                    "tab_id": tab.id,
                                    "tab_name": tab.name,
                                    "program": pane.program,
                                    "cwd": pane.cwd,
                                    "alive": alive,
                                    "online": online,
                                    "state": status,
                                    "unread_count": unread,
                                    "native_mailbox": native_mb,
                                    "waiting": is_waiting,
                                    "machine": local_machine,
                                    "is_self": is_self,
                                });
                                if is_self {
                                    self_entry = Some(entry.clone());
                                }
                                if include_self || !is_self {
                                    all_entries.push((same_ws, entry));
                                }
                            }
                        }
                    }
                    // Snapshot virtual global-MCP agents & release RwLock immediately (zero writer starvation at 400+ agents!)
                    let now_ms_peers = now_epoch_ms;
                    let mut stale_va_ids: Vec<String> = Vec::new();
                    let va_snapshot: Vec<VirtualAgentRecord> = state
                        .virtual_agents
                        .read()
                        .map(|va| va.values().cloned().collect())
                        .unwrap_or_default();
                    all_entries.reserve(va_snapshot.len());
                    for rec in va_snapshot {
                        if seen_sids.contains(&rec.seat_id) {
                            continue;
                        }
                        let is_self = caller_seat
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(&rec.seat_id));
                        let pkey = rec.seat_id.trim().to_ascii_lowercase();
                        let (mcp_online, is_waiting, _) = presence_map
                            .get(&pkey)
                            .copied()
                            .unwrap_or((None, false, true));
                        let status = if mcp_online == Some(false) {
                            "offline"
                        } else if is_waiting {
                            "waiting_for_message"
                        } else {
                            "online"
                        };
                        let slug = lattice_storage::canonical_seat_slug(&rec.seat_id);
                        let unread = counts_snapshot.get(&slug).copied().unwrap_or(0);
                        // Evict stale offline virtual MCP seats older than 120s so closed sessions never bloat peer lists or traces
                        if !is_self
                            && status == "offline"
                            && unread == 0
                            && now_ms_peers.saturating_sub(rec.last_seen_ms) > 120_000
                        {
                            stale_va_ids.push(rec.seat_id);
                            continue;
                        }
                        let same_ws = caller_ws_id
                            .as_deref()
                            .is_none_or(|cws| rec.workspace_id == cws);
                        let entry = json!({
                            "seat_id": rec.seat_id,
                            "name": rec.name,
                            "target": rec.seat_id,
                            "workspace_id": rec.workspace_id,
                            "workspace_name": "mcp-session",
                            "same_workspace": same_ws,
                            "tab_id": "",
                            "tab_name": rec.name,
                            "program": "mcp-agent",
                            "cwd": "",
                            "alive": true,
                            "online": status != "offline",
                            "state": status,
                            "unread_count": unread,
                            "native_mailbox": true,
                            "waiting": is_waiting,
                            "machine": local_machine,
                            "is_self": is_self,
                            "virtual_mcp": true,
                        });
                        if is_self {
                            self_entry = Some(entry.clone());
                        }
                        if include_self || !is_self {
                            all_entries.push((same_ws, entry));
                        }
                    }
                    if !stale_va_ids.is_empty()
                        && let Ok(mut va) = state.virtual_agents.try_write()
                    {
                        for sid in stale_va_ids {
                            va.remove(&sid);
                        }
                    }
                    // Include live active Bundle Seats (lock-free RwLock snapshot — zero Storage lock!)
                    // so panes and orchestrator seats seamlessly discover & message each other in <1ms.
                    for seat in state.engine.active_seats_snapshot() {
                        if seen_sids.contains(&seat.seat_id) {
                            continue;
                        }
                        let is_self = caller_seat
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(&seat.seat_id));
                        let pkey = seat.seat_id.trim().to_ascii_lowercase();
                        let (_, is_waiting, native_mb) = presence_map
                            .get(&pkey)
                            .copied()
                            .unwrap_or((None, false, false));
                        let slug = lattice_storage::canonical_seat_slug(&seat.seat_id);
                        let unread = counts_snapshot.get(&slug).copied().unwrap_or(0);
                        let status = if is_waiting {
                            "waiting_for_message"
                        } else {
                            seat.status.as_str()
                        };
                        seen_sids.insert(seat.seat_id.clone());
                        let entry = json!({
                            "seat_id": seat.seat_id,
                            "name": seat.seat_key(),
                            "role": seat.role,
                            "kind": "seat",
                            "run_id": seat.run_id,
                            "target": seat.seat_id,
                            "workspace_id": "",
                            "workspace_name": "orchestrator-seats",
                            "same_workspace": true,
                            "tab_id": "",
                            "tab_name": seat.seat_key(),
                            "program": seat.harness,
                            "harness": seat.harness,
                            "cwd": seat.worktree_path.unwrap_or_default(),
                            "alive": true,
                            "online": true,
                            "state": status,
                            "unread_count": unread,
                            "native_mailbox": native_mb || true,
                            "waiting": is_waiting,
                            "machine": local_machine,
                            "is_self": is_self,
                        });
                        if is_self {
                            self_entry = Some(entry.clone());
                        }
                        if include_self || !is_self {
                            all_entries.push((true, entry));
                        }
                    }
                    // Include active Orchestrator main seat when alive or consuming mailbox
                    let orch_sid = "orchestrator:main";
                    if !seen_sids.contains(orch_sid) {
                        let orch_alive = state.pty.is_alive(orch_sid);
                        let (orch_mcp, orch_waiting, orch_native) = presence_map
                            .get(orch_sid)
                            .copied()
                            .unwrap_or((None, false, false));
                        let is_self = caller_seat
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(orch_sid));
                        if is_self || orch_alive || orch_native || orch_mcp == Some(true) {
                            let slug = lattice_storage::canonical_seat_slug(orch_sid);
                            let unread = counts_snapshot.get(&slug).copied().unwrap_or(0);
                            let orch_harness = state.orchestrator.harness();
                            let entry = json!({
                                "seat_id": orch_sid,
                                "name": "Orchestrator",
                                "role": "orchestrator",
                                "kind": "orchestrator",
                                "target": orch_sid,
                                "workspace_id": "",
                                "workspace_name": "orchestrator",
                                "same_workspace": true,
                                "tab_id": "",
                                "tab_name": "Orchestrator",
                                "program": orch_harness,
                                "harness": orch_harness,
                                "cwd": "",
                                "alive": orch_alive,
                                "online": true,
                                "state": if orch_waiting { "waiting_for_message" } else { "online" },
                                "unread_count": unread,
                                "native_mailbox": true,
                                "waiting": orch_waiting,
                                "machine": local_machine,
                                "is_self": is_self,
                            });
                            if is_self {
                                self_entry = Some(entry.clone());
                            }
                            if include_self || !is_self {
                                all_entries.push((true, entry));
                            }
                        }
                    }
                    // Sort same-workspace peers FIRST so agents never confuse unrelated workspaces!
                    all_entries.sort_by(|a, b| b.0.cmp(&a.0));
                    let has_same_ws_teammates = all_entries.iter().any(|(same, e)| {
                        *same && !e["is_self"].as_bool().unwrap_or(false)
                    });
                    if scope == "workspace" && caller_ws_id.is_some() && has_same_ws_teammates {
                        for (same, e) in all_entries {
                            if same {
                                peers.push(e);
                            } else {
                                other_workspaces_peers_count += 1;
                            }
                        }
                    } else {
                        peers = all_entries.into_iter().map(|(_, e)| e).collect();
                    }
                }
            }

            if let Some(ref q) = find_query {
                peers.retain(|p| {
                    let hay = format!(
                        "{} {} {} {} {}",
                        p["name"].as_str().unwrap_or(""),
                        p["seat_id"].as_str().unwrap_or(""),
                        p["tab_name"].as_str().unwrap_or(""),
                        p["workspace_name"].as_str().unwrap_or(""),
                        p["program"].as_str().unwrap_or("")
                    )
                    .to_ascii_lowercase();
                    hay.contains(q)
                });
            }

            if is_whoami {
                let teammates: Vec<Value> = peers
                    .into_iter()
                    .filter(|p| !p["is_self"].as_bool().unwrap_or(false))
                    .collect();
                let teammate_count = teammates.len();
                let online_count = teammates
                    .iter()
                    .filter(|p| p["online"].as_bool().unwrap_or(true))
                    .count();
                let self_val = self_entry.unwrap_or_else(|| json!({
                    "seat_id": caller_seat,
                    "machine": local_machine,
                }));
                let compact_whoami = params
                    .get("compact")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if teammate_count > 64 {
                    // At large fleet scale (>64 agents), return identity + counts + compact 32-peer
                    // sample on `whoami` (full 400+ roster is served via `list_teammates` fast path).
                    let sample: Vec<Value> = teammates.into_iter().take(32).collect();
                    jsonrpc_ok(
                        id,
                        json!({
                            "self": self_val,
                            "teammates": sample,
                            "teammates_truncated": true,
                            "teammate_count": teammate_count,
                            "online_teammates_count": online_count,
                            "shell_panes_hidden": shell_panes_hidden,
                            "exited_panes_hidden": exited_panes_hidden,
                            "other_workspaces_peers_count": other_workspaces_peers_count,
                            "machine": local_machine,
                        }),
                    )
                } else if compact_whoami {
                    // Compact MCP `whoami`: zero duplicate `peers`/`agents` copies (cuts token usage 3x!)
                    jsonrpc_ok(
                        id,
                        json!({
                            "self": self_val,
                            "teammates": teammates,
                            "teammate_count": teammate_count,
                            "online_teammates_count": online_count,
                            "shell_panes_hidden": shell_panes_hidden,
                            "exited_panes_hidden": exited_panes_hidden,
                            "other_workspaces_peers_count": other_workspaces_peers_count,
                            "machine": local_machine,
                        }),
                    )
                } else {
                    jsonrpc_ok(
                        id,
                        json!({
                            "self": self_val,
                            "teammates": teammates,
                            "peers": teammates,
                            "agents": teammates,
                            "teammate_count": teammate_count,
                            "online_teammates_count": online_count,
                            "shell_panes_hidden": shell_panes_hidden,
                            "exited_panes_hidden": exited_panes_hidden,
                            "other_workspaces_peers_count": other_workspaces_peers_count,
                            "machine": local_machine,
                        }),
                    )
                }
            } else {
                let total_count = peers.len();
                if total_count > 64 {
                    jsonrpc_ok(
                        id,
                        json!({
                            "self": self_entry,
                            "peers": peers,
                            "count": total_count,
                            "total": total_count,
                            "shell_panes_hidden": shell_panes_hidden,
                            "exited_panes_hidden": exited_panes_hidden,
                            "other_workspaces_peers_count": other_workspaces_peers_count,
                            "machine": local_machine,
                        }),
                    )
                } else {
                    jsonrpc_ok(
                        id,
                        json!({
                            "self": self_entry,
                            "peers": peers,
                            "agents": peers,
                            "matches": peers,
                            "count": total_count,
                            "total": total_count,
                            "shell_panes_hidden": shell_panes_hidden,
                            "exited_panes_hidden": exited_panes_hidden,
                            "other_workspaces_peers_count": other_workspaces_peers_count,
                            "machine": local_machine,
                        }),
                    )
                }
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "msg.ack") => {
            let Some(msg_id) = params.get("msg_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.msg_id", None);
            };
            let caller_seat = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => Some(auth_sid.as_str()),
                _ => params
                    .get("seat_id")
                    .or_else(|| params.get("caller_seat"))
                    .or_else(|| params.get("_caller_seat_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            };
            let result = params.get("result").cloned();
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .ack_agent_message(msg_id, caller_seat, result)
            };
            match res {
                Ok(msg) => jsonrpc_ok(id, json!({ "message": msg, "acked": true })),
                Err(StorageError::Forbidden(msg)) => jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None),
                Err(StorageError::NotFound(msg)) => jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "msg.list") => {
            let thread_id = params
                .get("correlation_id")
                .or_else(|| params.get("thread_id"))
                .and_then(|v| v.as_str());
            let recipient = params
                .get("seat_id")
                .or_else(|| params.get("recipient"))
                .and_then(|v| v.as_str());
            let from_seat = params.get("from_seat").and_then(|v| v.as_str());
            let status = params.get("status").and_then(|v| v.as_str());
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(100)
                .clamp(1, 1000) as usize;

            let res = {
                let st = state.store.lock().unwrap();
                if let ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } = role
                {
                    let auth_slug = canonical_seat_slug(auth_sid);
                    st.list_agent_messages(recipient, from_seat, thread_id, status, 0, 1000)
                        .map(|(mut rows, _)| {
                            rows.retain(|m| {
                                seat_id_matches(Some(&m.to_target), auth_sid)
                                    || seat_id_matches(Some(&m.from_seat), auth_sid)
                                    || (!auth_slug.is_empty()
                                        && (m.to_target_slug == auth_slug
                                            || canonical_seat_slug(&m.from_seat) == auth_slug))
                            });
                            let total = rows.len();
                            let page: Vec<_> =
                                rows.into_iter().skip(offset).take(limit).collect();
                            (page, total)
                        })
                } else {
                    st.list_agent_messages(recipient, from_seat, thread_id, status, offset, limit)
                }
            };
            match res {
                Ok((messages, total)) => jsonrpc_ok(
                    id,
                    json!({
                        "messages": messages,
                        "total": total,
                        "offset": offset,
                        "limit": limit,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (
            ClientRole::Control | ClientRole::Adapter { .. },
            "msg.reply" | "agent.reply" | "session.pane.reply",
        ) => {
            let is_agent_reply = matches!(method, "agent.reply" | "session.pane.reply");
            let explicit_reply_id = params
                .get("in_reply_to")
                .or_else(|| params.get("msg_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let orig = if let Some(ref in_reply_to) = explicit_reply_id {
                match { state.store.lock().unwrap().get_agent_message(in_reply_to) } {
                    Ok(m) => m,
                    Err(StorageError::NotFound(msg)) => {
                        return jsonrpc_err(id, ERR_NOT_FOUND, msg, None);
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            } else {
                // Auto-reply to the most recent message received by the caller's seat!
                let caller_for_lookup = match role {
                    ClientRole::Adapter {
                        seat_id: auth_sid, ..
                    } => Some(auth_sid.clone()),
                    _ => param_nonempty_str(&params, &["from_seat", "seat_id", "_caller_seat_id"]),
                };
                let Some(ref lookup_seat) = caller_for_lookup else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "missing params.in_reply_to (or from_seat for auto-reply)",
                        None,
                    );
                };
                let recent = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .list_agent_inbox_messages(lookup_seat, None, 20)
                };
                match recent {
                    Ok(mut msgs) => {
                        msgs.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));
                        let Some(latest) = msgs.into_iter().next() else {
                            return jsonrpc_err(
                                id,
                                ERR_NOT_FOUND,
                                format!("no received messages found for seat '{lookup_seat}' to reply to"),
                                None,
                            );
                        };
                        latest
                    }
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                }
            };
            let from_seat = match role {
                ClientRole::Adapter {
                    seat_id: auth_sid, ..
                } => {
                    let auth_slug = canonical_seat_slug(auth_sid);
                    let is_participant = seat_id_matches(Some(&orig.to_target), auth_sid)
                        || seat_id_matches(Some(&orig.from_seat), auth_sid)
                        || (!auth_slug.is_empty()
                            && (orig.to_target_slug == auth_slug
                                || canonical_seat_slug(&orig.from_seat) == auth_slug));
                    if !is_participant {
                        return jsonrpc_err(
                            id,
                            ERR_FORBIDDEN_SCOPE,
                            "FORBIDDEN_SCOPE: adapter cannot reply to a message it is not a participant of",
                            None,
                        );
                    }
                    auth_sid.clone()
                }
                _ => param_nonempty_str(&params, &["from_seat", "_caller_seat_id"])
                    .unwrap_or_else(|| orig.to_target.clone()),
            };
            let reply_target = orig
                .payload
                .get("_reply_to_seat")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| {
                    orig.reply_to
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.starts_with("am_"))
                        .map(String::from)
                })
                .unwrap_or_else(|| orig.from_seat.clone());
            let correlation_id = orig
                .correlation_id
                .clone()
                .unwrap_or_else(|| orig.msg_id.clone());

            // Preserve exact message bytes (including leading indentation & trailing `\r\n`)!
            let mut text = params
                .get("text")
                .or_else(|| params.get("message"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_default();
            let mut payload = params.get("payload").cloned().unwrap_or(Value::Null);
            if let Some(body) = params.get("body") {
                match body {
                    Value::String(s) => {
                        if text.is_empty() {
                            text = s.clone();
                        }
                    }
                    Value::Null => {}
                    other => {
                        if payload.is_null() {
                            payload = other.clone();
                        }
                    }
                }
            }

            let reply_to_machine = params
                .get("to_machine")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| {
                    orig.payload
                        .get("_origin_machine")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                });
            let reply_is_remote = reply_to_machine
                .as_deref()
                .is_some_and(|m| !m.eq_ignore_ascii_case(&state.local_machine_id) && !m.eq_ignore_ascii_case("local"));
            if reply_is_remote {
                if is_remote_mesh {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: remote mesh peer cannot relay msg.reply to another peer machine",
                        None,
                    );
                }
                if matches!(role, ClientRole::Adapter { .. }) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: adapter cannot relay msg.reply to remote machines",
                        None,
                    );
                }
            }
            let reply_lane = params
                .get("lane")
                .and_then(|v| v.as_str())
                .map(|s| normalize_msg_lane(Some(s), Some(&correlation_id), &from_seat))
                .unwrap_or_else(|| msg_lane_of(&orig));
            if payload.is_null() {
                payload = json!({ "_lane": reply_lane });
            } else if let Some(obj) = payload.as_object_mut() {
                obj.insert("_lane".to_string(), json!(reply_lane));
            }
            if let Some(mode) = params
                .get("delivery_mode")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    orig.payload
                        .get("_delivery_mode")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| if is_agent_reply { Some("mailbox") } else { None })
            {
                if payload.is_null() {
                    payload = json!({ "_delivery_mode": mode });
                } else if let Some(obj) = payload.as_object_mut() {
                    obj.insert("_delivery_mode".to_string(), json!(mode));
                }
            }
            let no_reply_needed = params
                .get("no_reply_needed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || params
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .is_some_and(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "ack" | "final" | "fyi"));
            if no_reply_needed {
                if payload.is_null() {
                    payload = json!({ "_no_reply_needed": true });
                } else if let Some(obj) = payload.as_object_mut() {
                    obj.insert("_no_reply_needed".to_string(), json!(true));
                }
            }
            let reply_input = AgentMessageEnqueueInput {
                from_seat,
                to_machine: reply_to_machine,
                to_target: reply_target,
                correlation_id: Some(correlation_id.clone()),
                reply_to: Some(orig.msg_id.clone()),
                subject: params
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| orig.subject.as_ref().map(|s| format!("Re: {s}"))),
                priority: params
                    .get("priority")
                    .and_then(|v| v.as_i64())
                    .and_then(|p| i32::try_from(p).ok())
                    .or(Some(orig.priority)),
                max_attempts: params
                    .get("max_attempts")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok()),
                deliver_when_idle: params
                    .get("deliver_when_idle")
                    .or_else(|| params.get("require_idle"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                wake_agent: params
                    .get("wake_agent")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!no_reply_needed),
                delay_ms: params.get("delay_ms").and_then(|v| v.as_u64()),
                ttl_ms: params.get("ttl_ms").and_then(|v| v.as_u64()),
                idempotency_key: params
                    .get("idempotency_key")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                text,
                payload,
            };
            if reply_is_remote {
                let remote_target = reply_input.to_machine.as_deref().unwrap_or("").to_string();
                let mut stamped = reply_input;
                if stamped.payload.is_null() {
                    stamped.payload = json!({ "_origin_machine": state.local_machine_id });
                } else if let Some(obj) = stamped.payload.as_object_mut() {
                    obj.insert("_origin_machine".to_string(), json!(state.local_machine_id));
                }
                let mut fwd = serde_json::to_value(&stamped).unwrap_or_else(|_| json!({}));
                if let Some(obj) = fwd.as_object_mut() {
                    obj.remove("to_machine");
                }
                match state
                    .federation
                    .send_remote_agent_message(&remote_target, fwd)
                    .await
                {
                    Ok(resp) => {
                        return jsonrpc_ok(
                            id,
                            json!({
                                "forwarded": true,
                                "to_machine": remote_target,
                                "in_reply_to": orig.msg_id,
                                "correlation_id": correlation_id,
                                "lane": reply_lane,
                                "remote_response": resp,
                            }),
                        );
                    }
                    Err(e) => {
                        return jsonrpc_err(
                            id,
                            ERR_CONFLICT,
                            format!("failed to deliver remote reply to '{remote_target}': {e}"),
                            None,
                        );
                    }
                }
            }
            let enforce_limit = matches!(role, ClientRole::Adapter { .. });
            let res = if !enforce_limit && reply_input.idempotency_key.is_none() {
                state
                    .concurrent_store
                    .enqueue_agent_message_concurrent(&reply_input, is_remote_mesh)
            } else {
                state
                    .store
                    .lock()
                    .unwrap()
                    .enqueue_agent_message_with_origin(&reply_input, enforce_limit, is_remote_mesh)
            };
            match res {
                Ok((msg, deduplicated)) => {
                    let inbox_seq = if !deduplicated {
                        let seq = state.mailbox_hub.notify_seat(&msg.to_target);
                        state.loop_supervisor.notify_queue_activity();
                        seq
                    } else {
                        state.mailbox_hub.inbox_seq(&msg.to_target)
                    };
                    let (sender_unread, sender_unread_lanes) = if msg.from_seat != "control" {
                        let slug = canonical_seat_slug(&msg.from_seat);
                        let cnt = state
                            .pending_msg_counts
                            .read()
                            .ok()
                            .and_then(|g| g.get(&slug).copied())
                            .unwrap_or(0);
                        (cnt, Vec::<String>::new())
                    } else {
                        (0, Vec::new())
                    };
                    let name_map = session::seat_display_names_cached(&state.data_dir);
                    let to_name = name_map
                        .get(&msg.to_target)
                        .cloned()
                        .unwrap_or_else(|| msg.to_target.clone());
                    let recipient_mcp = state.mailbox_hub.is_mcp_online(&msg.to_target);
                    let recipient_status = if state.mailbox_hub.has_active_waiter(&msg.to_target) {
                        "waiting_for_message"
                    } else if recipient_mcp == Some(true) {
                        "online_mailbox"
                    } else if recipient_mcp == Some(false) {
                        "offline_disconnected"
                    } else if state.pty.is_alive(&msg.to_target) {
                        "online_pty"
                    } else {
                        "offline_queued"
                    };
                    jsonrpc_ok(
                        id,
                        json!({
                            "message": msg,
                            "msg_id": msg.msg_id,
                            "lane": reply_lane,
                            "delivered_to": msg.to_target,
                            "delivered_to_name": to_name,
                            "recipient_status": recipient_status,
                            "in_reply_to": orig.msg_id,
                            "correlation_id": correlation_id,
                            "deduplicated": deduplicated,
                            "inbox_seq": inbox_seq,
                            "your_unread_count": sender_unread,
                            "your_unread_lanes": sender_unread_lanes,
                        }),
                    )
                }
                Err(StorageError::CapacityExceeded(msg)) => {
                    jsonrpc_err(id, ERR_CONFLICT, msg, None)
                }
                Err(StorageError::InvalidInput(msg)) => {
                    jsonrpc_err(id, ERR_INVALID_PARAMS, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "msg.overview") => {
            let target_machines: Option<Vec<String>> = if is_remote_mesh {
                // Never allow a remote mesh peer to fan out across Node A's other peers.
                Some(vec!["local".to_string()])
            } else {
                params
                    .get("target_machines")
                    .or_else(|| params.get("machines"))
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            };
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(3000);
            let overview = collect_multimachine_resource_overview(
                state.store.clone(),
                "msg",
                target_machines,
                Vec::new(),
                timeout_ms,
            )
            .await;
            jsonrpc_ok(id, overview)
        }

        // Adapter-scoped RPCs (strictly bound to authenticated Seat ID; ADR-0013)
        (ClientRole::Adapter { seat_id, .. }, "adapter.hook.event") => {
            let target_seat = params.get("seat_id").and_then(|v| v.as_str()).unwrap_or("");
            if target_seat != seat_id {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: adapter cannot emit hook events for another seat",
                    None,
                );
            }
            let ev = params.get("event").and_then(|v| v.as_str()).unwrap_or("");
            jsonrpc_ok(
                id,
                json!({ "accepted": true, "seat_id": seat_id, "event": ev }),
            )
        }
        (
            ClientRole::Adapter {
                seat_id,
                instance_id,
            },
            "adapter.transcript.append",
        ) => {
            let run_id = params.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
            let entry_role = params
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("assistant");
            let content = params
                .get("content_text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let structured = params
                .get("structured")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = {
                let mut st = state.store.lock().unwrap();
                if adapter_seat_run_id(&st, seat_id).as_deref() != Some(run_id) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: run_id must match authenticated seat's run",
                        None,
                    );
                }
                st.append_transcript(
                    run_id,
                    seat_id,
                    Some(instance_id.as_str()),
                    entry_role,
                    content,
                    &structured,
                )
            };
            match res {
                Ok(seq) => jsonrpc_ok(id, json!({ "recorded": true, "seq": seq })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Adapter { seat_id, .. }, "mailbox.poll") => {
            let res = { state.store.lock().unwrap().poll_mailbox(seat_id) };
            match res {
                Ok(messages) => jsonrpc_ok(id, json!({ "messages": messages })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Adapter { seat_id, .. }, "mailbox.ack") => {
            let Some(msg_id) = params.get("message_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.message_id", None);
            };
            let res = { state.store.lock().unwrap().ack_message(seat_id, msg_id) };
            match res {
                Ok(acked) => jsonrpc_ok(
                    id,
                    json!({ "acknowledged": acked, "message_id": msg_id }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Adapter { seat_id, .. }, "mailbox.send") => {
            let src = params
                .get("source_seat_id")
                .and_then(|v| v.as_str())
                .unwrap_or(seat_id.as_str());
            if src != seat_id {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: source_seat_id must match authenticated seat_id",
                    None,
                );
            }
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            {
                let st = state.store.lock().unwrap();
                if adapter_seat_run_id(&st, seat_id).as_deref() != Some(run_id) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: mailbox.send run_id must match authenticated seat's run",
                        None,
                    );
                }
            }
            let msg_id = params
                .get("message_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("msg_{}", Uuid::now_v7().simple()));
            let dest = params
                .get("destination_seat_id")
                .and_then(|v| v.as_str())
                .unwrap_or("$runtime");
            if dest != "$runtime" {
                let st = state.store.lock().unwrap();
                if adapter_seat_run_id(&st, dest).as_deref() != Some(run_id) {
                    return jsonrpc_err(
                        id,
                        ERR_FORBIDDEN_SCOPE,
                        "FORBIDDEN_SCOPE: mailbox.send destination_seat_id must be '$runtime' or belong to the same run",
                        None,
                    );
                }
            }
            let text = params
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let msg = DurableMessage {
                message_id: msg_id.clone(),
                run_id: run_id.to_string(),
                correlation_id: params
                    .get("correlation_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("corr_default")
                    .to_string(),
                source_seat_id: seat_id.clone(),
                destination_seat_id: dest.to_string(),
                msg_type: MessageType::Clarification,
                timestamp: now_rfc3339(),
                delivery_status: DeliveryStatus::Queued,
                idempotency_key: None,
                parts: vec![Part::Text {
                    text: text.to_string(),
                }],
                artifacts: vec![],
            };
            let res = { state.store.lock().unwrap().record_message(&msg) };
            match res {
                Ok(already_recorded) => jsonrpc_ok(
                    id,
                    json!({ "message_id": msg_id, "already_recorded": already_recorded }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        // Bounded parallel sub-job delegation (callable by both Control CLI and strictly scoped Adapter Seat)
        (ClientRole::Control, "seat.delegate") | (ClientRole::Adapter { .. }, "seat.delegate") => {
            let scoped_seat = match &*role {
                ClientRole::Adapter { seat_id, .. } => Some(seat_id.as_str()),
                _ => None,
            };
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            let parent_seat_id = params
                .get("parent_seat_id")
                .and_then(|v| v.as_str())
                .or(scoped_seat)
                .unwrap_or("");
            if parent_seat_id.is_empty() {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.parent_seat_id", None);
            }
            if let Some(auth_sid) = scoped_seat
                && parent_seat_id != auth_sid
            {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: adapter cannot delegate on behalf of another seat",
                    None,
                );
            }
            let Some(delegate_role) = params.get("role").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.role", None);
            };
            let tasks: Vec<String> = params
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .filter(|s| !s.trim().is_empty())
                        .collect()
                })
                .unwrap_or_default();
            match state
                .engine
                .execute_delegates(run_id, parent_seat_id, delegate_role, tasks)
                .await
            {
                Ok(res) => jsonrpc_ok(id, res),
                Err(RuntimeError::Storage(StorageError::NotFound(msg))) => {
                    jsonrpc_err(id, ERR_NOT_FOUND, msg, None)
                }
                Err(RuntimeError::Execution(msg)) if msg.starts_with("FORBIDDEN_SCOPE:") => {
                    jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, msg, None)
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        // ── Mesh RBAC Policy (Simple Boolean Feature Toggles + Policy Access) ──
        (ClientRole::Control | ClientRole::Adapter { .. }, "policy.get") => {
            let res = {
                let st = state.store.lock().unwrap();
                st.get_mesh_policy().map(|p| {
                    if is_remote_mesh && !p.policy_read {
                        Err((
                            ERR_FORBIDDEN_SCOPE,
                            "Reading machine policies is disabled for this machine (policy_read=off)."
                                .to_string(),
                            Some(json!({ "policy_key": "policy_read" })),
                        ))
                    } else {
                        Ok(policy_get_payload(&st, &p))
                    }
                })
            };
            match res {
                Ok(Ok(payload)) => jsonrpc_ok(id, payload),
                Ok(Err((code, msg, data))) => jsonrpc_err(id, code, msg, data),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "policy.set") => {
            if matches!(role, ClientRole::Adapter { .. }) {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "Adapter role cannot mutate Mesh RBAC policies.",
                    Some(json!({ "policy_key": "policy_remote_update" })),
                );
            }
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            let res: Result<Value, (i32, String, Option<Value>)> = {
                let st = state.store.lock().unwrap();
                let mut policy = match st.get_mesh_policy() {
                    Ok(p) => p,
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                };
                if !is_local_cli && !policy.policy_remote_update {
                    Err((
                        ERR_FORBIDDEN_SCOPE,
                        "Remote policy updates are disabled for this machine (policy_remote_update=off). Run `lattice policy set policy_remote_update on` locally to allow."
                            .to_string(),
                        Some(json!({ "policy_key": "policy_remote_update" })),
                    ))
                } else if let Some(updates) = params.get("updates").and_then(|v| v.as_object()) {
                    if updates.is_empty() {
                        Err((
                            ERR_INVALID_PARAMS,
                            "params.updates must be a non-empty object of { feature: bool }"
                                .to_string(),
                            None,
                        ))
                    } else {
                        let mut apply_err = None;
                        for (k, v) in updates {
                            let Some(flag) = v.as_bool() else {
                                apply_err = Some((
                                    ERR_INVALID_PARAMS,
                                    format!("policy value for '{k}' must be a boolean"),
                                    None,
                                ));
                                break;
                            };
                            if let Err(msg) = policy.set_feature(k, flag) {
                                apply_err = Some((ERR_INVALID_PARAMS, msg, None));
                                break;
                            }
                        }
                        if let Some(err) = apply_err {
                            Err(err)
                        } else {
                            st.set_mesh_policy(&policy)
                                .map(|()| policy_get_payload(&st, &policy))
                                .map_err(|e| (-32603, e.to_string(), None))
                        }
                    }
                } else {
                    let feature = params
                        .get("feature")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let enabled = params.get("enabled").and_then(|v| v.as_bool());
                    match (feature, enabled) {
                        (Some(f), Some(en)) => match policy.set_feature(f, en) {
                            Ok(()) => st
                                .set_mesh_policy(&policy)
                                .map(|()| policy_get_payload(&st, &policy))
                                .map_err(|e| (-32603, e.to_string(), None)),
                            Err(msg) => Err((ERR_INVALID_PARAMS, msg, None)),
                        },
                        _ => Err((
                            ERR_INVALID_PARAMS,
                            "policy.set requires { feature: string, enabled: bool } or { updates: { <feature>: bool } }".to_string(),
                            None,
                        )),
                    }
                }
            };
            match res {
                Ok(payload) => jsonrpc_ok(id, payload),
                Err((code, msg, data)) => jsonrpc_err(id, code, msg, data),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "policy.reset") => {
            if matches!(role, ClientRole::Adapter { .. }) {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "Adapter role cannot reset Mesh RBAC policies.",
                    Some(json!({ "policy_key": "policy_remote_update" })),
                );
            }
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            let res: Result<Value, (i32, String, Option<Value>)> = {
                let st = state.store.lock().unwrap();
                let current = match st.get_mesh_policy() {
                    Ok(p) => p,
                    Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
                };
                if !is_local_cli && !current.policy_remote_update {
                    Err((
                        ERR_FORBIDDEN_SCOPE,
                        "Remote policy updates are disabled for this machine (policy_remote_update=off). Run `lattice policy set policy_remote_update on` locally to allow."
                            .to_string(),
                        Some(json!({ "policy_key": "policy_remote_update" })),
                    ))
                } else {
                    st.reset_mesh_policy()
                        .map(|p| policy_get_payload(&st, &p))
                        .map_err(|e| (-32603, e.to_string(), None))
                }
            };
            match res {
                Ok(payload) => jsonrpc_ok(id, payload),
                Err((code, msg, data)) => jsonrpc_err(id, code, msg, data),
            }
        }
        (ClientRole::Control, "profile.list") => {
            let st = state.store.lock().unwrap();
            let active = st.active_security_profile_name();
            let live_policy = st.get_mesh_policy().unwrap_or_default();
            let profiles = st.list_security_profiles();
            let items: Vec<Value> = profiles
                .iter()
                .map(|p| {
                    let drift = lattice_storage::profile_policy_drift(p, &live_policy);
                    json!({
                        "name": p.name,
                        "scenario": p.scenario,
                        "description": p.description,
                        "builtin": p.builtin,
                        "active": p.name == active,
                        "allow_public_derp": p.allow_public_derp,
                        "mtls_required": p.mtls_required,
                        "strict_localhost_auth": p.strict_localhost_auth,
                        "require_signed_release": p.require_signed_release,
                        "sandbox_mode": p.sandbox_mode.as_str(),
                        "pair_once_default": p.pair_once_default,
                        "pair_window_secs": p.pair_window_secs,
                        "max_active_controllers": p.max_active_controllers,
                        "default_remote_ttl_secs": p.default_remote_ttl_secs,
                        "enabled_toggles": p.mesh_policy.enabled_count(),
                        "total_toggles": MeshRbacPolicy::total_count(),
                        "system_remote_upgrade": p.mesh_policy.system_remote_upgrade,
                        "drift_count": if p.name == active { drift.len() } else { 0 },
                    })
                })
                .collect();
            jsonrpc_ok(
                id,
                json!({
                    "active_profile": active,
                    "profiles": items,
                }),
            )
        }
        (ClientRole::Control, "profile.get") => {
            let st = state.store.lock().unwrap();
            let active = st.active_security_profile_name();
            let target_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&active)
                .to_string();
            let live_policy = st.get_mesh_policy().unwrap_or_default();
            match st.get_security_profile(&target_name) {
                Some(prof) => {
                    let drift = lattice_storage::profile_policy_drift(&prof, &live_policy);
                    jsonrpc_ok(
                        id,
                        json!({
                            "active": prof.name == active,
                            "profile": prof,
                            "drift": drift,
                        }),
                    )
                }
                None => jsonrpc_err(
                    id,
                    ERR_NOT_FOUND,
                    format!("security profile '{target_name}' not found"),
                    None,
                ),
            }
        }
        (ClientRole::Control, "profile.apply") => {
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            if !is_local_cli {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "Security profiles can only be applied locally via the Lattice CLI (`lattice profile apply <name>`).",
                    Some(json!({ "policy_key": "policy_remote_update" })),
                );
            }
            let Some(name) = params.get("name").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "profile.apply requires { name }", None);
            };
            let st = state.store.lock().unwrap();
            match st.apply_security_profile(name) {
                Ok((prof, policy)) => {
                    let _ = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Info,
                        "profile.applied",
                        "cli",
                        None,
                        None,
                        "local",
                        "ok",
                        Some(&format!("applied profile '{}'", prof.name)),
                    );
                    jsonrpc_ok(
                        id,
                        json!({
                            "applied": prof.name,
                            "profile": prof,
                            "policy": policy_get_payload(&st, &policy),
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "profile.save") => {
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            if !is_local_cli {
                return jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, "profile.save is local CLI only", None);
            }
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "profile.save requires { name }", None);
            };
            let desc = params.get("description").and_then(|v| v.as_str());
            let st = state.store.lock().unwrap();
            match st.save_custom_security_profile(name, desc) {
                Ok(prof) => jsonrpc_ok(id, json!({ "saved": true, "profile": prof })),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "profile.delete") => {
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            if !is_local_cli {
                return jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, "profile.delete is local CLI only", None);
            }
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "profile.delete requires { name }", None);
            };
            let st = state.store.lock().unwrap();
            match st.delete_custom_security_profile(name) {
                Ok(deleted) => jsonrpc_ok(id, json!({ "deleted": deleted, "name": name })),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "security.lockdown") => {
            let is_local_cli = !is_remote_mesh
                && is_local_cli_control(
                    matches!(role, ClientRole::Control),
                    auth_role,
                    client_name,
                    provenance,
                );
            if !is_local_cli {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "security.lockdown can only be executed locally via `lattice lockdown`",
                    None,
                );
            }
            let reason = params
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("operator invoked lattice lockdown");
            let st = state.store.lock().unwrap();
            match st.apply_security_profile("lockdown") {
                Ok((prof, policy)) => {
                    let audit_entry = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Critical,
                        "security.lockdown",
                        "cli",
                        None,
                        None,
                        "local",
                        "ok",
                        Some(reason),
                    )
                    .ok();
                    jsonrpc_ok(
                        id,
                        json!({
                            "locked_down": true,
                            "active_profile": prof.name,
                            "enabled_toggles": policy.enabled_count(),
                            "audit_seq": audit_entry.map(|e| e.seq),
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e, None),
            }
        }
        (ClientRole::Control, "audit.tail") => {
            if is_remote_mesh {
                return jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, "audit.tail is local-only", None);
            }
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n.clamp(1, 500) as usize)
                .unwrap_or(50);
            let min_sev = params
                .get("severity")
                .and_then(|v| v.as_str())
                .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "info" => Some(lattice_storage::AuditSeverity::Info),
                    "warn" | "warning" => Some(lattice_storage::AuditSeverity::Warn),
                    "critical" | "crit" => Some(lattice_storage::AuditSeverity::Critical),
                    _ => None,
                });
            let prefix = params.get("event").and_then(|v| v.as_str());
            match lattice_storage::read_audit_tail(
                &lattice_storage::default_audit_log_path(),
                limit,
                min_sev,
                prefix,
            ) {
                Ok(entries) => jsonrpc_ok(
                    id,
                    json!({
                        "path": lattice_storage::default_audit_log_path().display().to_string(),
                        "entries": entries,
                    }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e, None),
            }
        }
        (ClientRole::Control, "audit.verify") => {
            if is_remote_mesh {
                return jsonrpc_err(id, ERR_FORBIDDEN_SCOPE, "audit.verify is local-only", None);
            }
            let report = lattice_storage::verify_audit_chain(&lattice_storage::default_audit_log_path());
            jsonrpc_ok(id, serde_json::to_value(report).unwrap_or_default())
        }
        (ClientRole::Control, "policy.overview") => {
            if is_remote_mesh {
                return jsonrpc_err(
                    id,
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: RPC 'policy.overview' is local-only and forbidden for remote mesh peers",
                    None,
                );
            }
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .map(|t| t.clamp(200, 30_000))
                .unwrap_or(3_000);
            let machine_filter: Option<Vec<String>> = params
                .get("machines")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.as_str().map(str::trim).filter(|s| !s.is_empty()))
                        .map(String::from)
                        .collect()
                });
            let (local_mid, local_payload) = {
                let st = state.store.lock().unwrap();
                let mid = st.local_machine_id();
                let pol = st.get_mesh_policy().unwrap_or_default();
                let payload = policy_get_payload(&st, &pol);
                (mid, payload)
            };
            let mut peers = state.federation.list_peers().await;
            if let Some(ref filter) = machine_filter {
                if !filter.is_empty()
                    && !filter
                        .iter()
                        .any(|f| f.eq_ignore_ascii_case("all") || f == "*")
                {
                    peers.retain(|p| {
                        filter.iter().any(|f| {
                            f.eq_ignore_ascii_case(&p.machine_id)
                                || f.eq_ignore_ascii_case(&p.machine_name)
                        })
                    });
                }
            }
            let sem = Arc::new(tokio::sync::Semaphore::new(16));
            let mut js: tokio::task::JoinSet<(Option<Value>, Value)> =
                tokio::task::JoinSet::new();
            for peer in peers {
                let sem_c = Arc::clone(&sem);
                js.spawn(async move {
                    let _permit = sem_c.acquire_owned().await;
                    let t0 = std::time::Instant::now();
                    match rpc_peer(&peer, "policy.get", json!({}), timeout_ms).await {
                        Ok((val, clock_offset_ms)) => {
                            let lat = t0.elapsed().as_millis() as i64;
                            let mut peer_obj = val.as_object().cloned().unwrap_or_default();
                            peer_obj
                                .entry("machine_id".to_string())
                                .or_insert_with(|| json!(peer.machine_id));
                            peer_obj.insert(
                                "machine_name".to_string(),
                                json!(peer.machine_name),
                            );
                            peer_obj.insert("status".to_string(), json!("ok"));
                            peer_obj.insert("latency_ms".to_string(), json!(lat));
                            peer_obj.insert(
                                "clock_offset_ms".to_string(),
                                json!(clock_offset_ms),
                            );
                            let can_remote_update = peer_obj
                                .get("can_remote_update")
                                .and_then(|v| v.as_bool())
                                .or_else(|| {
                                    peer_obj
                                        .get("policy")
                                        .and_then(|p| p.get("policy_remote_update"))
                                        .and_then(|v| v.as_bool())
                                })
                                .unwrap_or(false);
                            peer_obj
                                .entry("can_remote_update".to_string())
                                .or_insert_with(|| json!(can_remote_update));
                            peer_obj
                                .entry("policy_read".to_string())
                                .or_insert_with(|| json!(true));
                            peer_obj
                                .entry("local_only_mutation".to_string())
                                .or_insert_with(|| json!(!can_remote_update));
                            let status = json!({
                                "machine_id": peer.machine_id,
                                "machine_name": peer.machine_name,
                                "status": "ok",
                                "latency_ms": lat,
                                "clock_offset_ms": clock_offset_ms,
                                "can_remote_update": can_remote_update,
                                "policy_read": true,
                            });
                            (Some(Value::Object(peer_obj)), status)
                        }
                        Err(err) => {
                            let lat = t0.elapsed().as_millis() as i64;
                            let policy_read_denied = err.contains("policy_read=off")
                                || err.contains("Reading machine policies is disabled");
                            let kind = if policy_read_denied {
                                "denied"
                            } else if err.starts_with("timeout:") {
                                "timeout"
                            } else if err.starts_with("offline:") {
                                "offline"
                            } else {
                                "error"
                            };
                            let mut status = json!({
                                "machine_id": peer.machine_id,
                                "machine_name": peer.machine_name,
                                "status": kind,
                                "latency_ms": lat,
                                "error": err,
                            });
                            if policy_read_denied {
                                status["policy_key"] = json!("policy_read");
                                status["policy_read"] = json!(false);
                            }
                            (None, status)
                        }
                    }
                });
            }
            let mut peer_results = Vec::new();
            let mut peer_statuses = vec![json!({
                "machine_id": local_mid,
                "machine_name": local_mid,
                "status": "ok",
                "latency_ms": 0,
            })];
            let mut remote_statuses = Vec::new();
            while let Some(joined) = js.join_next().await {
                if let Ok((maybe_peer, status)) = joined {
                    if let Some(p) = maybe_peer {
                        peer_results.push(p);
                    }
                    remote_statuses.push(status);
                }
            }
            peer_results.sort_by(|a, b| {
                a["machine_id"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["machine_id"].as_str().unwrap_or(""))
            });
            remote_statuses.sort_by(|a, b| {
                a["machine_id"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["machine_id"].as_str().unwrap_or(""))
            });
            peer_statuses.extend(remote_statuses);
            let local_only_mutation = local_payload["local_only_mutation"]
                .as_bool()
                .unwrap_or(true);
            jsonrpc_ok(
                id,
                json!({
                    "ok": true,
                    "local_only_mutation": local_only_mutation,
                    "can_remote_update": !local_only_mutation,
                    "local": local_payload,
                    "peers": peer_results,
                    "peer_status": peer_statuses,
                }),
            )
        }
        (ClientRole::Adapter { .. }, _) => jsonrpc_err(
            id,
            ERR_FORBIDDEN_SCOPE,
            "FORBIDDEN_SCOPE: adapter role cannot invoke control RPC",
            None,
        ),
        _ => jsonrpc_err(
            id,
            ERR_METHOD_NOT_FOUND,
            format!("Method not found: {method}"),
            None,
        ),
    }
}

const MAX_LOOPS_PER_SEAT: usize = 8;
const MAX_FLOWS_PER_SEAT: usize = 4;

fn seat_scope_for_adapter(store: &Storage, seat_id: &str) -> SeatScope {
    let run_id = adapter_seat_run_id(store, seat_id);
    SeatScope {
        seat_id: seat_id.to_string(),
        seat_slug: canonical_seat_slug(seat_id),
        run_id,
    }
}

#[allow(dead_code)]
fn is_local_machine_target(store: &Storage, target: Option<&str>) -> bool {
    let Some(t) = target.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if t.eq_ignore_ascii_case("local") {
        return true;
    }
    let local_mid = store.local_machine_id();
    t.eq_ignore_ascii_case(&local_mid)
}

/// Checks whether an evaluator kind string denotes a sandbox/command verifier.
fn evaluator_kind_is_sandbox(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "sandbox" | "verifier" | "command"
    )
}

/// Recursively checks an eval RPC payload/manifest for any sandbox/verifier evaluator kind.
fn json_contains_sandbox_evaluator(val: &Value) -> bool {
    match val {
        Value::Object(map) => {
            for key in ["kind", "type", "evaluator_kind"] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str())
                    && evaluator_kind_is_sandbox(s)
                {
                    return true;
                }
            }
            if let Some(evs) = map.get("evaluators")
                && json_contains_sandbox_evaluator(evs)
            {
                return true;
            }
            if let Some(eval_obj) = map.get("eval")
                && json_contains_sandbox_evaluator(eval_obj)
            {
                return true;
            }
            false
        }
        Value::Array(arr) => arr.iter().any(json_contains_sandbox_evaluator),
        _ => false,
    }
}

/// Strictly resolves a bundle `run_id` for a seat ID, refusing to misinterpret multi-segment
/// host pane addresses (`m1:w1:t1:p1`) or `orchestrator:main` as bundle run IDs.
fn strict_bundle_run_id_for_seat(store: &Storage, seat_id: &str) -> Option<String> {
    let trimmed = seat_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seat) = store.get_seat(trimmed)
        && let Some(rid) = seat["run_id"].as_str().filter(|s| !s.trim().is_empty())
    {
        return Some(rid.trim().to_string());
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() == 2 {
        let prefix = parts[0].trim();
        let role = parts[1].trim();
        let p_low = prefix.to_ascii_lowercase();
        if !prefix.is_empty()
            && !role.is_empty()
            && p_low != "orchestrator"
            && p_low != "pane"
            && p_low != "agent"
            && !(p_low.starts_with('t') && role.to_ascii_lowercase().starts_with('p'))
        {
            return Some(prefix.to_string());
        }
    }
    None
}

fn looks_like_raw_host_pane_target(target: &str) -> bool {
    let low = target.trim().to_ascii_lowercase();
    if low.starts_with("pane-") || low.starts_with("pane:") {
        return true;
    }
    let segs: Vec<&str> = low.split(':').collect();
    if segs.len() >= 3 {
        return true;
    }
    if segs.len() == 2 && segs[0].starts_with('t') && segs[1].starts_with('p') {
        return true;
    }
    // Bare short pane ID like `px3m` or `p12ab`
    if segs.len() == 1
        && low.len() >= 2
        && low.len() <= 8
        && low.starts_with('p')
        && low[1..].chars().all(|c| c.is_ascii_alphanumeric())
        && low[1..].chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

fn param_nonempty_str(params: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = params
            .get(*k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn normalize_msg_lane(raw: Option<&str>, correlation_id: Option<&str>, from_seat: &str) -> String {
    if let Some(l) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        let cleaned: String = l.chars().filter(|c| !c.is_control()).take(64).collect();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    if let Some(cid) = correlation_id.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("thread:{}", cid.chars().take(56).collect::<String>());
    }
    let from = from_seat.trim();
    if from.is_empty() {
        "default".to_string()
    } else {
        format!("from:{}", from.chars().take(58).collect::<String>())
    }
}

fn msg_lane_of(msg: &lattice_storage::QueuedAgentMessage) -> String {
    if let Some(l) = msg
        .payload
        .get("_lane")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return l.to_string();
    }
    normalize_msg_lane(None, msg.correlation_id.as_deref(), &msg.from_seat)
}

/// Fair multi-lane round-robin ordering with priority preemption:
/// - Preserves strict FIFO inside each lane
/// - Sorts lanes by `(max_priority desc, oldest_created_at_ms asc)`
/// - Interleaves 1 message per lane per round so no chatty sender can starve concurrent senders
///   targeting the same recipient.
fn interleave_messages_by_lane(
    msgs: Vec<lattice_storage::QueuedAgentMessage>,
) -> (Vec<lattice_storage::QueuedAgentMessage>, Vec<Value>) {
    use std::collections::{BTreeMap, VecDeque};

    let mut by_lane: BTreeMap<String, Vec<lattice_storage::QueuedAgentMessage>> = BTreeMap::new();
    for m in msgs {
        let lane = msg_lane_of(&m);
        by_lane.entry(lane).or_default().push(m);
    }

    let mut lane_buckets: Vec<(String, i32, i64, VecDeque<lattice_storage::QueuedAgentMessage>)> =
        Vec::with_capacity(by_lane.len());
    for (lane, mut list) in by_lane {
        list.sort_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.msg_id.cmp(&b.msg_id))
        });
        let max_prio = list.iter().map(|m| m.priority).max().unwrap_or(0);
        let oldest_ms = list.first().map(|m| m.created_at_ms).unwrap_or(i64::MAX);
        lane_buckets.push((lane, max_prio, oldest_ms, VecDeque::from(list)));
    }
    lane_buckets.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let lanes_summary: Vec<Value> = lane_buckets
        .iter()
        .map(|(lane, max_prio, _, q)| {
            let mut senders: Vec<String> = Vec::new();
            for m in q {
                if !senders.iter().any(|s| s == &m.from_seat) {
                    senders.push(m.from_seat.clone());
                }
            }
            let latest = q.back();
            json!({
                "lane": lane,
                "count": q.len(),
                "max_priority": max_prio,
                "from_seats": senders,
                "latest_msg_id": latest.map(|m| m.msg_id.as_str()),
                "latest_thread_id": latest.and_then(|m| m.correlation_id.as_deref()),
                "latest_subject": latest.and_then(|m| m.subject.as_deref()),
            })
        })
        .collect();

    let mut ordered = Vec::new();
    loop {
        let mut pushed_any = false;
        for (_, _, _, q) in &mut lane_buckets {
            if let Some(m) = q.pop_front() {
                ordered.push(m);
                pushed_any = true;
            }
        }
        if !pushed_any {
            break;
        }
    }
    (ordered, lanes_summary)
}

fn summarize_other_lanes(
    all_pending: &[lattice_storage::QueuedAgentMessage],
    returned_ids: &std::collections::HashSet<String>,
) -> Vec<Value> {
    let remaining: Vec<_> = all_pending
        .iter()
        .filter(|m| !returned_ids.contains(&m.msg_id))
        .cloned()
        .collect();
    if remaining.is_empty() {
        return Vec::new();
    }
    interleave_messages_by_lane(remaining).1
}

fn enrich_msg_with_names(
    msg: &lattice_storage::QueuedAgentMessage,
    name_map: &HashMap<String, String>,
) -> Value {
    let mut v = serde_json::to_value(msg).unwrap_or_else(|_| json!({}));
    let lane = msg_lane_of(msg);
    let from_name = name_map
        .get(&msg.from_seat)
        .cloned()
        .unwrap_or_else(|| msg.from_seat.clone());
    let to_name = name_map
        .get(&msg.to_target)
        .cloned()
        .unwrap_or_else(|| msg.to_target.clone());
    if let Some(obj) = v.as_object_mut() {
        obj.insert("lane".to_string(), json!(lane));
        obj.insert("from_name".to_string(), json!(from_name));
        obj.insert("to_name".to_string(), json!(to_name));
    }
    v
}

/// Validates that `ClientRole::Adapter` (`auth_sid`) is allowed to send a message to `to_target`.
/// Rejects `orchestrator:main`, control/system targets, raw host panes, and seats from other runs.
fn validate_adapter_msg_target(
    st: &Storage,
    data_dir: &Path,
    auth_sid: &str,
    to_target: &str,
) -> Result<(), String> {
    let trimmed = to_target.trim();
    let low = trimmed.to_ascii_lowercase();
    if low.is_empty()
        || low == "orchestrator"
        || low.starts_with("orchestrator:")
        || low == "control"
        || low == "host"
        || low == "$host"
        || low == "system"
    {
        return Err(format!(
            "FORBIDDEN_SCOPE: adapter cannot send msg.send to privileged target '{trimmed}'"
        ));
    }
    if looks_like_raw_host_pane_target(trimmed) {
        return Err(format!(
            "FORBIDDEN_SCOPE: adapter cannot send msg.send to raw host pane '{trimmed}'"
        ));
    }
    let sess = session::load(data_dir);
    if session::resolve_target(&sess, trimmed).is_some() {
        return Err(format!(
            "FORBIDDEN_SCOPE: adapter cannot send msg.send to host session pane '{trimmed}'"
        ));
    }

    let auth_run = strict_bundle_run_id_for_seat(st, auth_sid);
    let target_run = strict_bundle_run_id_for_seat(st, trimmed);
    match (auth_run, target_run) {
        (Some(ar), Some(tr)) if ar == tr => Ok(()),
        (Some(ar), Some(tr)) => Err(format!(
            "FORBIDDEN_SCOPE: adapter seat '{auth_sid}' (run '{ar}') cannot send msg.send to seat '{trimmed}' in different run '{tr}'"
        )),
        (Some(ar), None) => Err(format!(
            "FORBIDDEN_SCOPE: adapter seat '{auth_sid}' (run '{ar}') cannot send msg.send to non-run target '{trimmed}'"
        )),
        (None, _) => {
            if trimmed == auth_sid {
                Ok(())
            } else {
                Err(format!(
                    "FORBIDDEN_SCOPE: adapter seat '{auth_sid}' cannot send msg.send to foreign target '{trimmed}'"
                ))
            }
        }
    }
}

/// Checks whether a resource name (`queue`, `loop`, `flow`) falls strictly within THIS seat's
/// own namespace (`agent:<slug>:*` or `seat.<slug>.*`), NOT a run-wide shared `run:<run_id>:*`
/// namespace that sibling seats in the same run could collide on.
fn adapter_owns_exact_seat_namespace(scope: &SeatScope, name: &str) -> Option<String> {
    let low = name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    let slug = if !scope.seat_slug.trim().is_empty() {
        canonical_seat_slug(&scope.seat_slug)
    } else {
        canonical_seat_slug(&scope.seat_id)
    };
    if !slug.is_empty() {
        let agent_pfx = format!("agent:{slug}:");
        if let Some(rest) = low.strip_prefix(&agent_pfx)
            && !rest.is_empty()
        {
            return Some(format!("agent:{slug}"));
        }
        let seat_pfx = format!("seat.{slug}.");
        if let Some(rest) = low.strip_prefix(&seat_pfx)
            && !rest.is_empty()
        {
            return Some(format!("agent:{slug}"));
        }
    }
    None
}

fn queue_owned_by_scope(scope: &SeatScope, cfg: &WorkQueueConfig) -> bool {
    if cfg.control_only {
        return false;
    }
    if let Some(ref owner) = cfg.owner_seat_id {
        return owner.trim() == scope.seat_id;
    }
    adapter_owns_exact_seat_namespace(scope, &cfg.name).is_some()
}

fn can_adapter_access_queue_strict(
    scope: &SeatScope,
    cfg: &WorkQueueConfig,
    admin_op: bool,
) -> bool {
    if cfg.control_only {
        return false;
    }
    if let Some(ref owner) = cfg.owner_seat_id {
        return owner.trim() == scope.seat_id;
    }
    if adapter_owns_exact_seat_namespace(scope, &cfg.name).is_some() {
        return true;
    }
    let low_name = cfg.name.trim().to_ascii_lowercase();
    let foreign_scoped_name = low_name.starts_with("agent:")
        || low_name.starts_with("seat.")
        || low_name.starts_with("run:");
    let ns_low = cfg.namespace.trim().to_ascii_lowercase();
    let is_host_ns = ns_low.is_empty() || ns_low == "host";
    if foreign_scoped_name || !is_host_ns {
        return false;
    }
    !admin_op
}

fn can_adapter_access_loop(scope: &SeatScope, cfg: &NativeLoopConfig) -> bool {
    if let Some(ref owner) = cfg.owner_seat_id {
        return owner.trim() == scope.seat_id;
    }
    adapter_owns_exact_seat_namespace(scope, &cfg.name).is_some()
}

fn can_adapter_access_flow(scope: &SeatScope, spec: &FlowSpec) -> bool {
    if let Some(ref owner) = spec.owner_seat_id {
        return owner.trim() == scope.seat_id;
    }
    adapter_owns_exact_seat_namespace(scope, &spec.name).is_some()
}

fn pause_loops_for_seat(state: &DaemonState, seat_id: &str) {
    let paused = {
        state
            .store
            .lock()
            .unwrap()
            .pause_loops_for_owner_seat(seat_id)
            .unwrap_or(0)
    };
    if paused > 0 {
        state.loop_supervisor.notify_config_changed();
    }
}

fn pause_loops_for_run(state: &DaemonState, run_id: &str) {
    let paused = {
        let mut st = state.store.lock().unwrap();
        let mut total = 0usize;
        if let Ok(seats) = st.list_seats(run_id) {
            for s in seats {
                if let Some(sid) = s.get("seat_id").and_then(|v| v.as_str()) {
                    total += st.pause_loops_for_owner_seat(sid).unwrap_or(0);
                }
            }
        }
        total += st.pause_loops_for_owner_seat(run_id).unwrap_or(0);
        total
    };
    if paused > 0 {
        state.loop_supervisor.notify_config_changed();
    }
}

fn normalize_queue_input_json(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if !obj.contains_key("name")
        && let Some(q) = obj.get("queue").cloned()
    {
        obj.insert("name".to_string(), q);
    }
    if !obj.contains_key("default_max_attempts")
        && let Some(v) = obj.get("max_attempts").cloned()
    {
        obj.insert("default_max_attempts".to_string(), v);
    }
    if !obj.contains_key("default_visibility_timeout_ms")
        && let Some(v) = obj.get("lease_ms").cloned()
    {
        obj.insert("default_visibility_timeout_ms".to_string(), v);
    }
}

fn normalize_webhook_input_json(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if !obj.contains_key("slug")
        && let Some(n) = obj.get("name").cloned()
    {
        obj.insert("slug".to_string(), n);
    }
    if !obj.contains_key("secret_name") {
        for alias in ["secret_ref", "auth_secret", "signing_secret"] {
            if let Some(v) = obj.get(alias).cloned().filter(|v| !v.is_null()) {
                obj.insert("secret_name".to_string(), v);
                break;
            }
        }
    }
}

fn normalize_adapter_input_json(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if let Some(auth_obj) = obj.get_mut("auth").and_then(|v| v.as_object_mut())
        && !auth_obj.contains_key("secret_name")
    {
        for alias in ["secret_ref", "auth_secret"] {
            if let Some(v) = auth_obj.get(alias).cloned().filter(|v| !v.is_null()) {
                auth_obj.insert("secret_name".to_string(), v);
                break;
            }
        }
    }
}

fn validate_control_file_watch_paths(paths: &[String], data_dir: &Path) -> Result<(), String> {
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "/proc",
        "/sys",
        "/dev",
        "/etc",
        "/root",
        "/private/etc",
        "/System",
        "/private/var/db",
    ];
    let is_forbidden_path_str = |candidate: &str| -> bool {
        candidate == "/"
            || FORBIDDEN_PREFIXES
                .iter()
                .any(|f| candidate == *f || candidate.starts_with(&format!("{f}/")))
            || candidate.contains("/.ssh")
            || candidate.contains("/.gnupg")
            || candidate.contains("/.aws")
    };
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!("invalid watch_path '{raw}'"));
        }
        let p = Path::new(trimmed);
        if p.exists() {
            let canon = validate_watch_path(trimmed, data_dir)?;
            let canon_str = canon.to_string_lossy();
            if is_forbidden_path_str(&canon_str) {
                return Err(format!(
                    "watch_path '{trimmed}' rejected by canonical path jail"
                ));
            }
        } else {
            if is_forbidden_path_str(trimmed) {
                return Err(format!(
                    "watch_path '{trimmed}' rejected by canonical path jail"
                ));
            }
            // Canonicalize the deepest existing parent directory so symlinks (including macOS
            // `/etc` -> `/private/etc` or user symlinks pointing into forbidden roots) cannot bypass the jail.
            let mut ancestor = p.parent();
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            if let Some(name) = p.file_name() {
                tail.push(name.to_os_string());
            }
            while let Some(dir) = ancestor {
                if dir.exists() {
                    if let Ok(canon_dir) = fs::canonicalize(dir) {
                        let mut reconstructed = canon_dir.clone();
                        for comp in tail.iter().rev() {
                            reconstructed.push(comp);
                        }
                        let reconstructed_str = reconstructed.to_string_lossy();
                        if is_forbidden_path_str(&reconstructed_str) {
                            return Err(format!(
                                "watch_path '{trimmed}' rejected by canonical path jail"
                            ));
                        }
                        if canon_dir != Path::new("/") {
                            let _ = validate_watch_path(&canon_dir.to_string_lossy(), data_dir)?;
                        }
                    }
                    break;
                }
                if let Some(name) = dir.file_name() {
                    tail.push(name.to_os_string());
                }
                ancestor = dir.parent();
            }
        }
    }
    Ok(())
}

fn resolve_adapter_allowed_root(
    st: &Storage,
    scope: &SeatScope,
    data_dir: &Path,
) -> Result<PathBuf, String> {
    let try_valid_root = |raw: &str| -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let canon = fs::canonicalize(trimmed).ok()?;
        if !canon.is_dir() || canon == Path::new("/") {
            return None;
        }
        let canon_str = canon.to_string_lossy();
        validate_watch_path(&canon_str, data_dir).ok()?;
        Some(canon)
    };

    // 1. Seat's recorded worktree_path from Storage
    if let Ok(seat) = st.get_seat(&scope.seat_id)
        && let Some(wt) = seat["worktree_path"].as_str()
        && let Some(root) = try_valid_root(wt)
    {
        return Ok(root);
    }

    // 2. Interactive session pane/workspace cwd from session.json
    let sess = session::load(data_dir);
    if let Some(resolved) = session::resolve_target(&sess, &scope.seat_id)
        && let Some(root) = try_valid_root(&resolved.cwd)
    {
        return Ok(root);
    }

    // 3. Parent run's declared repo/workspace/cwd input
    if let Some(ref rid) = scope.run_id
        && let Ok(summary) = st.get_run_summary(rid)
        && let Some(inputs) = summary.get("inputs")
    {
        for key in ["repo", "workspace", "cwd"] {
            if let Some(p) = inputs.get(key).and_then(|v| v.as_str())
                && let Some(root) = try_valid_root(p)
            {
                return Ok(root);
            }
        }
    }

    // 4. Fallback to process current_dir ONLY if strictly valid and non-root
    if let Ok(cwd) = std::env::current_dir()
        && let Some(root) = try_valid_root(&cwd.to_string_lossy())
    {
        return Ok(root);
    }

    // Fail closed — never allow unscoped file_watch roots for adapters.
    Err(format!(
        "FORBIDDEN_SCOPE: cannot determine canonical workspace root for adapter seat '{}'",
        scope.seat_id
    ))
}

fn validate_adapter_file_watch_paths(
    st: &Storage,
    scope: &SeatScope,
    paths: &[String],
    data_dir: &Path,
) -> Result<PathBuf, String> {
    if paths.is_empty() {
        return Err("file_watch loop requires at least one watch_path".into());
    }
    let allowed_root = resolve_adapter_allowed_root(st, scope, data_dir)?;
    for raw in paths {
        let canonical = validate_watch_path(raw, data_dir)?;
        if !canonical.starts_with(&allowed_root) {
            return Err(format!(
                "FORBIDDEN_SCOPE: adapter file_watch path '{}' is outside allowed workspace scope '{}'",
                canonical.display(),
                allowed_root.display()
            ));
        }
    }
    Ok(allowed_root)
}

fn validate_and_scope_adapter_loop(
    st: &Storage,
    scope: &SeatScope,
    input: &mut NativeLoopUpsertInput,
    data_dir: &Path,
    enforce_quota: bool,
) -> Result<(), (i32, String)> {
    let norm_name =
        normalize_loop_name(&input.name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
    let Some(owned_ns) = adapter_owns_exact_seat_namespace(scope, &norm_name) else {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            format!(
                "FORBIDDEN_SCOPE: adapter seat '{}' may only create/manage loops in its own namespace (agent:{}:* or seat.{}.*)",
                scope.seat_id, scope.seat_slug, scope.seat_slug
            ),
        ));
    };
    if let Ok(existing_loop) = st.get_native_loop(&norm_name)
        && !can_adapter_access_loop(scope, &existing_loop)
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            format!(
                "FORBIDDEN_SCOPE: adapter seat '{}' cannot overwrite loop '{}' owned by another seat",
                scope.seat_id, existing_loop.name
            ),
        ));
    }

    if enforce_quota {
        let existing = st.list_native_loops().unwrap_or_default();
        let already_exists = existing.iter().any(|l| l.name == norm_name);
        if !already_exists {
            let owned_count = existing
                .iter()
                .filter(|l| can_adapter_access_loop(scope, l))
                .count();
            if owned_count >= MAX_LOOPS_PER_SEAT {
                return Err((
                    ERR_CONFLICT,
                    format!(
                        "seat '{}' reached maximum native loop quota ({MAX_LOOPS_PER_SEAT})",
                        scope.seat_id
                    ),
                ));
            }
        }
    }

    // Never trust client-supplied internal confinement metadata.
    input.source.extra.remove("_allowed_root");

    // Forbid remote machine targets anywhere in source/action for Adapter role.
    if let Some(ref am) = input.action.agent_machine
        && !am.trim().is_empty()
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            format!(
                "FORBIDDEN_SCOPE: adapter loops cannot set action.agent_machine ('{}')",
                am.trim()
            ),
        ));
    }
    for key in ["target_machine", "source_machine", "machine"] {
        if let Some(val) = input.source.extra.get(key)
            && !val.is_null()
        {
            let non_empty = val
                .as_str()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(true);
            if non_empty {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter loops cannot specify source.extra.{key}"
                    ),
                ));
            }
        }
    }
    for key in ["target_machine", "machine"] {
        if let Some(val) = input.action.extra.get(key)
            && !val.is_null()
        {
            let non_empty = val
                .as_str()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(true);
            if non_empty {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter loops cannot specify action.extra.{key}"
                    ),
                ));
            }
        }
    }

    let kind = input.kind.trim().to_ascii_lowercase();
    if kind == "file_watch" {
        let mut watch_paths = input.source.watch_paths.clone();
        if let Some(extra_wp) = input.source.extra.get("watch_path")
            && !extra_wp.is_null()
        {
            let Some(wp_str) = extra_wp.as_str() else {
                return Err((
                    ERR_INVALID_PARAMS,
                    "loop source.extra.watch_path must be a string".to_string(),
                ));
            };
            if !wp_str.trim().is_empty() {
                watch_paths.push(wp_str.to_string());
            }
        }
        let allowed_root_canon =
            validate_adapter_file_watch_paths(st, scope, &watch_paths, data_dir).map_err(|msg| {
                let code = if msg.starts_with("FORBIDDEN_SCOPE:") {
                    ERR_FORBIDDEN_SCOPE
                } else {
                    ERR_INVALID_PARAMS
                };
                (code, msg)
            })?;
        input.source.extra.insert(
            "_allowed_root".to_string(),
            json!(allowed_root_canon),
        );
    }

    let check_adapter_ref = |adapter_name: &str, ctx_desc: &str| -> Result<(), (i32, String)> {
        let trimmed = adapter_name.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        match st.get_api_adapter(trimmed) {
            Ok(cfg) if !cfg.allow_adapter_invoke => Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter '{}' ({ctx_desc}) cannot be invoked by agents (allow_adapter_invoke=false)",
                    cfg.name
                ),
            )),
            Ok(_) => Ok(()),
            Err(StorageError::NotFound(msg)) => Err((ERR_NOT_FOUND, msg)),
            Err(e) => Err((ERR_INVALID_PARAMS, e.to_string())),
        }
    };

    if kind == "adapter_poll" {
        let adapter_name = input
            .source
            .adapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                (
                    ERR_INVALID_PARAMS,
                    "adapter_poll loop requires source.adapter".to_string(),
                )
            })?;
        check_adapter_ref(adapter_name, "source.adapter")?;
    }

    if let Some(ref action_adapter) = input.action.adapter {
        check_adapter_ref(action_adapter, "action.adapter")?;
    }

    // Forbid bundle execution, headless harness spawning, and arbitrary cwd override.
    let action_kind = input
        .action
        .kind
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(action_kind.as_str(), "bundle_run" | "bundle" | "start_bundle")
        || input.action.bundle_id.is_some()
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            "FORBIDDEN_SCOPE: adapter loops cannot trigger bundle execution".to_string(),
        ));
    }
    for forbidden_key in ["harness", "harness_override", "cwd"] {
        if input
            .action
            .extra
            .get(forbidden_key)
            .is_some_and(|v| !v.is_null())
        {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter loops cannot specify action.extra.{forbidden_key}"
                ),
            ));
        }
    }
    if input
        .action
        .extra
        .get("skip_enqueue")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            "FORBIDDEN_SCOPE: adapter loops cannot set action.extra.skip_enqueue=true".to_string(),
        ));
    }

    // Restrict ALL agent/PTY/agent_message/implicit/agent_watch targets strictly to scope.seat_id.
    let direct_pty = input
        .action
        .extra
        .get("direct_pty")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let is_agent_pty_action =
        matches!(action_kind.as_str(), "agent" | "headless_agent" | "pty") || direct_pty;
    let is_agent_msg_action = matches!(action_kind.as_str(), "agent_message" | "message");
    let is_agent_watch = kind == "agent_watch";

    if let Some(ref wt) = input.source.watch_target
        && !wt.trim().is_empty()
        && wt.trim() != scope.seat_id
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            format!(
                "FORBIDDEN_SCOPE: adapter loop source.watch_target '{}' must match authenticated seat '{}'",
                wt.trim(),
                scope.seat_id
            ),
        ));
    }
    // C5: Unconditionally enforce agent_target == scope.seat_id for ALL loop action kinds
    // (including agent_message, message, implicit actions with omitted kind, agent, pty, agent_watch).
    if let Some(ref target) = input.action.agent_target
        && !target.trim().is_empty()
        && target.trim() != scope.seat_id
    {
        return Err((
            ERR_FORBIDDEN_SCOPE,
            format!(
                "FORBIDDEN_SCOPE: adapter loop cannot target foreign seat '{}' (must be '{}')",
                target.trim(),
                scope.seat_id
            ),
        ));
    }
    for extra_target_key in ["seat_id", "to_target", "to_seat"] {
        if let Some(extra_val) = input.action.extra.get(extra_target_key)
            && !extra_val.is_null()
        {
            let Some(extra_sid) = extra_val.as_str() else {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter loop action.extra.{extra_target_key} must be a string matching the authenticated seat"
                    ),
                ));
            };
            if extra_sid.trim() != scope.seat_id {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter loop action.extra.{extra_target_key} '{}' must match authenticated seat '{}'",
                        extra_sid.trim(),
                        scope.seat_id
                    ),
                ));
            }
        }
    }
    if is_agent_msg_action {
        let has_self_target = input
            .action
            .agent_target
            .as_deref()
            .is_some_and(|t| t.trim() == scope.seat_id);
        if !has_self_target {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter agent_message action must explicitly set agent_target to authenticated seat '{}'",
                    scope.seat_id
                ),
            ));
        }
    }
    if is_agent_pty_action {
        let has_self_target = input
            .action
            .agent_target
            .as_deref()
            .is_some_and(|t| t.trim() == scope.seat_id)
            || input
                .action
                .extra
                .get("seat_id")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.trim() == scope.seat_id);
        if !has_self_target {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter agent action must target authenticated seat '{}'",
                    scope.seat_id
                ),
            ));
        }
    }
    if is_agent_watch {
        let has_self_watch = input
            .source
            .watch_target
            .as_deref()
            .is_some_and(|t| t.trim() == scope.seat_id)
            || input
                .action
                .agent_target
                .as_deref()
                .is_some_and(|t| t.trim() == scope.seat_id);
        if !has_self_watch {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter agent_watch loop must target authenticated seat '{}'",
                    scope.seat_id
                ),
            ));
        }
    }

    let check_queue_ref = |raw: &str| -> Result<(), (i32, String)> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let qref = lattice_runtime::pipeline_transform::parse_machine_queue_ref(trimmed).map_err(
            |e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("invalid queue reference '{raw}': {e}"),
                )
            },
        )?;
        if let Some(ref mach) = qref.machine {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter loop cannot access remote machine queue '{mach}:{}'",
                    qref.queue
                ),
            ));
        }
        if let Ok(qcfg) = st.get_work_queue(&qref.queue) {
            if !can_adapter_access_queue_strict(scope, &qcfg, false) {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter loop cannot access queue '{}'",
                        qcfg.name
                    ),
                ));
            }
        } else if adapter_owns_exact_seat_namespace(scope, &qref.queue).is_none() {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter loop cannot target foreign or non-existent queue '{}'",
                    qref.queue
                ),
            ));
        }
        Ok(())
    };

    if let Some(ref sq) = input.source.queue {
        check_queue_ref(sq)?;
    }
    if let Some(sources_val) = input.source.extra.get("sources")
        && !sources_val.is_null()
    {
        let Some(arr) = sources_val.as_array() else {
            return Err((
                ERR_INVALID_PARAMS,
                "loop source.extra.sources must be an array of queue names".to_string(),
            ));
        };
        for item in arr {
            let Some(raw_q) = item.as_str() else {
                return Err((
                    ERR_INVALID_PARAMS,
                    "loop source.extra.sources entries must be queue name strings".to_string(),
                ));
            };
            check_queue_ref(raw_q)?;
        }
    }
    if let Some(ref tq) = input.action.target_queue {
        check_queue_ref(tq)?;
    }
    if let Some(oq_val) = input.action.extra.get("output_queue")
        && !oq_val.is_null()
    {
        let Some(oq) = oq_val.as_str() else {
            return Err((
                ERR_INVALID_PARAMS,
                "loop action.extra.output_queue must be a string".to_string(),
            ));
        };
        check_queue_ref(oq)?;
    }

    // Validate every RouteRule in action.routes
    for rule in &input.action.routes {
        if let Some(ref tq) = rule.target_queue {
            check_queue_ref(tq)?;
        }
        if let Some(ref aname) = rule.adapter {
            check_adapter_ref(aname, &format!("action.routes[{}].adapter", rule.name))?;
        }
        if rule.bundle_id.is_some() {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter loop route '{}' cannot trigger bundle execution",
                    rule.name
                ),
            ));
        }
        if let Some(ref target) = rule.agent_target
            && !target.trim().is_empty()
            && target.trim() != scope.seat_id
        {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter loop route '{}' cannot target foreign seat '{}' (must be '{}')",
                    rule.name,
                    target.trim(),
                    scope.seat_id
                ),
            ));
        }
    }

    input.name = norm_name;
    input.namespace = Some(owned_ns);
    input.owner_seat_id = Some(scope.seat_id.clone());
    Ok(())
}

const FORBIDDEN_MANIFEST_SECRET_KEYS: &[&str] = &[
    "secret_value",
    "password",
    "token_value",
    "private_key_pem",
    "private_key",
    "api_key",
    "client_secret",
    "signing_secret_value",
    "raw_secret",
    "bearer_token",
    "access_token",
    "webhook_secret_value",
    "key_pem",
    "ca_key_pem",
];

fn check_manifest_for_plaintext_secrets(val: &Value, path: &str) -> Result<(), String> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let low = k.trim().to_ascii_lowercase();
                if FORBIDDEN_MANIFEST_SECRET_KEYS.contains(&low.as_str()) {
                    let is_empty = match v {
                        Value::Null => true,
                        Value::String(s) => s.trim().is_empty(),
                        _ => false,
                    };
                    if !is_empty {
                        return Err(format!(
                            "flow manifest rejected: plaintext secret field '{path}.{k}' is forbidden (store secrets in Lattice Vault via vault.set and reference by secret_name)"
                        ));
                    }
                }
                let child = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                check_manifest_for_plaintext_secrets(v, &child)?;
            }
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                check_manifest_for_plaintext_secrets(item, &format!("{path}[{idx}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn compile_and_apply_flow(
    role: &ClientRole,
    params: Value,
    state: &DaemonState,
) -> Result<Value, (i32, String)> {
    let dry_run = params
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 1. Parse manifest from YAML string, JSON string, or inline object
    let manifest: Value = if let Some(yaml_str) = params
        .get("manifest_yaml")
        .or_else(|| params.get("yaml"))
        .and_then(|v| v.as_str())
    {
        parse_yaml_1_2(yaml_str)
            .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid flow YAML: {e}")))?
    } else if let Some(json_str) = params.get("manifest_json").and_then(|v| v.as_str()) {
        serde_json::from_str::<Value>(json_str)
            .map_err(|e| (ERR_INVALID_PARAMS, format!("invalid flow JSON: {e}")))?
    } else if let Some(obj) = params
        .get("spec")
        .or_else(|| params.get("manifest"))
        .filter(|v| v.is_object())
    {
        obj.clone()
    } else if params.get("name").and_then(|v| v.as_str()).is_some() {
        params.clone()
    } else {
        return Err((
            ERR_INVALID_PARAMS,
            "missing flow manifest: provide params.manifest_yaml, params.manifest_json, or params.spec"
                .to_string(),
        ));
    };

    if !manifest.is_object() {
        return Err((
            ERR_INVALID_PARAMS,
            "flow manifest must be a YAML/JSON object".to_string(),
        ));
    }

    // 2. Security Rule: reject raw plaintext secrets anywhere in the manifest!
    check_manifest_for_plaintext_secrets(&manifest, "flow")
        .map_err(|msg| (ERR_INVALID_PARAMS, msg))?;

    let raw_name = manifest
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| (ERR_INVALID_PARAMS, "flow manifest missing required 'name'".to_string()))?;
    let flow_name =
        normalize_flow_name(raw_name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
    let description = manifest
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    // Parse queues[], adapters[], webhooks[], loops[]
    let mut queues: Vec<WorkQueueCreateInput> = Vec::new();
    if let Some(arr) = manifest.get("queues").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let mut norm = item.clone();
            normalize_queue_input_json(&mut norm);
            let q: WorkQueueCreateInput = serde_json::from_value(norm).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("invalid queues[{idx}] spec: {e}"),
                )
            })?;
            queues.push(q);
        }
    }

    let mut adapters: Vec<ApiAdapterUpsertInput> = Vec::new();
    if let Some(arr) = manifest.get("adapters").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let mut norm = item.clone();
            normalize_adapter_input_json(&mut norm);
            let a: ApiAdapterUpsertInput = serde_json::from_value(norm).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("invalid adapters[{idx}] spec: {e}"),
                )
            })?;
            adapters.push(a);
        }
    }

    let mut webhooks: Vec<WebhookUpsertInput> = Vec::new();
    if let Some(arr) = manifest.get("webhooks").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let mut norm = item.clone();
            normalize_webhook_input_json(&mut norm);
            let w: WebhookUpsertInput = serde_json::from_value(norm).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("invalid webhooks[{idx}] spec: {e}"),
                )
            })?;
            webhooks.push(w);
        }
    }

    let mut loops: Vec<NativeLoopUpsertInput> = Vec::new();
    if let Some(arr) = manifest.get("loops").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let l: NativeLoopUpsertInput = serde_json::from_value(item.clone()).map_err(|e| {
                (
                    ERR_INVALID_PARAMS,
                    format!("invalid loops[{idx}] spec: {e}"),
                )
            })?;
            loops.push(l);
        }
    }

    // 3. Phase 1: Full Validation (ZERO storage writes!)
    let mut st = state.store.lock().unwrap();
    let data_dir = st.data_dir().to_path_buf();

    let mut flow_namespace: Option<String> = None;
    let mut flow_owner_seat: Option<String> = None;

    if let ClientRole::Adapter {
        seat_id: auth_sid, ..
    } = role
    {
        if !adapters.is_empty() || !webhooks.is_empty() {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                "FORBIDDEN_SCOPE: adapters cannot define outbound API adapters or inbound webhooks in flow.apply".to_string(),
            ));
        }
        let scope = seat_scope_for_adapter(&st, auth_sid);
        let Some(owned_ns) = adapter_owns_exact_seat_namespace(&scope, &flow_name) else {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter flow name '{flow_name}' must be inside owned namespace (agent:{}:* or seat.{}.*)",
                    scope.seat_slug, scope.seat_slug
                ),
            ));
        };
        if let Ok(existing_flow) = st.get_flow_spec(&flow_name)
            && !can_adapter_access_flow(&scope, &existing_flow)
        {
            return Err((
                ERR_FORBIDDEN_SCOPE,
                format!(
                    "FORBIDDEN_SCOPE: adapter seat '{}' cannot overwrite flow '{}' owned by another seat",
                    scope.seat_id, existing_flow.name
                ),
            ));
        }
        flow_namespace = Some(owned_ns.clone());
        flow_owner_seat = Some(auth_sid.clone());

        let existing_flows = st.list_flow_specs().unwrap_or_default();
        let already_exists = existing_flows.iter().any(|f| f.name == flow_name);
        if !already_exists {
            let owned_flows = existing_flows
                .iter()
                .filter(|f| can_adapter_access_flow(&scope, f))
                .count();
            if owned_flows >= MAX_FLOWS_PER_SEAT {
                return Err((
                    ERR_CONFLICT,
                    format!(
                        "seat '{}' reached maximum flow quota ({MAX_FLOWS_PER_SEAT})",
                        scope.seat_id
                    ),
                ));
            }
        }

        // Validate queue names, ownership, and combined quota
        let existing_queues: HashSet<String> = st
            .list_work_queues()
            .unwrap_or_default()
            .into_iter()
            .filter(|q| queue_owned_by_scope(&scope, q))
            .map(|q| q.name)
            .collect();
        let mut projected_queues = existing_queues;
        for q in &mut queues {
            let qname =
                normalize_queue_name(&q.name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
            let Some(q_ns) = adapter_owns_exact_seat_namespace(&scope, &qname) else {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    format!(
                        "FORBIDDEN_SCOPE: adapter flow queue '{qname}' must be in owned namespace"
                    ),
                ));
            };
            if q.control_only == Some(true) {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: adapters cannot create control_only queues".to_string(),
                ));
            }
            if let Ok(existing_q) = st.get_work_queue(&qname) {
                if existing_q.control_only {
                    return Err((
                        ERR_FORBIDDEN_SCOPE,
                        format!(
                            "FORBIDDEN_SCOPE: adapters cannot modify or downgrade control_only queue '{qname}'"
                        ),
                    ));
                }
                if !queue_owned_by_scope(&scope, &existing_q) {
                    return Err((
                        ERR_FORBIDDEN_SCOPE,
                        format!(
                            "FORBIDDEN_SCOPE: adapter seat '{}' cannot overwrite queue '{qname}' owned by another seat",
                            scope.seat_id
                        ),
                    ));
                }
            }
            if let Some(ref dlq) = q.dead_letter_queue
                && !dlq.trim().is_empty()
                && adapter_owns_exact_seat_namespace(&scope, dlq).is_none()
            {
                return Err((
                    ERR_FORBIDDEN_SCOPE,
                    "FORBIDDEN_SCOPE: adapter dead_letter_queue must be in owned namespace"
                        .to_string(),
                ));
            }
            q.name = qname.clone();
            q.namespace = Some(q_ns);
            q.owner_seat_id = Some(auth_sid.clone());
            q.control_only = Some(false);
            projected_queues.insert(qname);
        }
        if projected_queues.len() > MAX_QUEUES_PER_SEAT {
            return Err((
                ERR_CONFLICT,
                format!(
                    "flow would exceed maximum queue quota ({MAX_QUEUES_PER_SEAT}) for seat '{}'",
                    scope.seat_id
                ),
            ));
        }

        // Validate loop names, ownership, and combined quota
        let existing_loops: HashSet<String> = st
            .list_native_loops()
            .unwrap_or_default()
            .into_iter()
            .filter(|l| can_adapter_access_loop(&scope, l))
            .map(|l| l.name)
            .collect();
        let mut projected_loops = existing_loops;
        for l in &mut loops {
            validate_and_scope_adapter_loop(&st, &scope, l, &data_dir, false)?;
            projected_loops.insert(l.name.clone());
        }
        if projected_loops.len() > MAX_LOOPS_PER_SEAT {
            return Err((
                ERR_CONFLICT,
                format!(
                    "flow would exceed maximum loop quota ({MAX_LOOPS_PER_SEAT}) for seat '{}'",
                    scope.seat_id
                ),
            ));
        }
    }

    // Validate every queue spec & NEVER downgrade an existing `control_only: true` queue
    let mut managed_queues = Vec::with_capacity(queues.len());
    for q in &mut queues {
        let qname =
            normalize_queue_name(&q.name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        if q.max_depth == Some(0) {
            return Err((
                ERR_INVALID_PARAMS,
                format!("queue '{qname}': max_depth must be >= 1"),
            ));
        }
        if let Some(ref dlq) = q.dead_letter_queue
            && !dlq.trim().is_empty()
        {
            let norm_dlq =
                normalize_queue_name(dlq).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
            if norm_dlq == qname {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("queue '{qname}': dead_letter_queue cannot reference itself"),
                ));
            }
        }
        if let Ok(existing_q) = st.get_work_queue(&qname)
            && existing_q.control_only
        {
            q.control_only = Some(true);
        }
        managed_queues.push(qname);
    }

    // Collect & verify ALL Vault secret references across adapters & webhooks BEFORE committing
    let mut vault_secrets_verified: Vec<String> = Vec::new();
    let mut verify_vault_ref = |sec: &str, ctx: &str| -> Result<(), (i32, String)> {
        let trimmed = sec.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        st.vault_get_secret_meta(trimmed).map_err(|e| {
            (
                ERR_NOT_FOUND,
                format!("Vault secret '{trimmed}' referenced by {ctx} does not exist: {e}"),
            )
        })?;
        if !vault_secrets_verified.iter().any(|s| s == trimmed) {
            vault_secrets_verified.push(trimmed.to_string());
        }
        Ok(())
    };

    // Validate adapters (including CRATES-FLOW-L6: reject static plaintext secret headers)
    const FORBIDDEN_STATIC_ADAPTER_HEADERS: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-auth-token",
        "cookie",
    ];
    let mut managed_adapters = Vec::with_capacity(adapters.len());
    for a in &adapters {
        let aname =
            normalize_adapter_name(&a.name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        let url = a.url.trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err((
                ERR_INVALID_PARAMS,
                format!("adapter '{aname}': url must start with http:// or https://"),
            ));
        }
        for (hdr_name, hdr_val) in &a.headers {
            let low_hdr = hdr_name.trim().to_ascii_lowercase();
            if FORBIDDEN_STATIC_ADAPTER_HEADERS.contains(&low_hdr.as_str())
                && !hdr_val.trim().is_empty()
            {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!(
                        "flow manifest rejected: adapter '{aname}' static plaintext secret header '{hdr_name}' is forbidden in adapters[].headers (store secrets in Lattice Vault via vault.set and reference via auth or header_secrets)"
                    ),
                ));
            }
        }
        if let Some(ref auth) = a.auth
            && let Some(ref sec) = auth.secret_name
        {
            verify_vault_ref(sec, &format!("adapter '{aname}' auth"))?;
        }
        for (hdr, sec) in &a.header_secrets {
            verify_vault_ref(sec, &format!("adapter '{aname}' header '{hdr}'"))?;
        }
        if let Some(ref tls) = a.tls {
            if let Some(ref sec) = tls.ca_cert_secret {
                verify_vault_ref(sec, &format!("adapter '{aname}' tls.ca_cert_secret"))?;
            }
            if let Some(ref sec) = tls.client_cert_secret {
                verify_vault_ref(sec, &format!("adapter '{aname}' tls.client_cert_secret"))?;
            }
            if let Some(ref sec) = tls.client_key_secret {
                verify_vault_ref(sec, &format!("adapter '{aname}' tls.client_key_secret"))?;
            }
        }
        managed_adapters.push(aname);
    }

    // Validate webhooks
    let mut managed_webhooks = Vec::with_capacity(webhooks.len());
    for w in &webhooks {
        let slug =
            normalize_webhook_slug(&w.slug).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        let auth_mode = w
            .auth_mode
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "hmac_sha256".to_string());
        if !WEBHOOK_AUTH_MODES.contains(&auth_mode.as_str()) {
            return Err((
                ERR_INVALID_PARAMS,
                format!("webhook '{slug}': invalid auth_mode '{auth_mode}'"),
            ));
        }
        if let Some(ref fmt) = w.auth_format {
            let f = fmt.trim().to_ascii_lowercase();
            if !WEBHOOK_AUTH_FORMATS.contains(&f.as_str()) {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!("webhook '{slug}': invalid auth_format '{fmt}'"),
                ));
            }
        }
        if auth_mode != "none" {
            let Some(ref sec) = w
                .secret_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err((
                    ERR_INVALID_PARAMS,
                    format!(
                        "webhook '{slug}' with auth_mode '{auth_mode}' requires 'secret_name' referencing a Vault secret"
                    ),
                ));
            };
            verify_vault_ref(sec, &format!("webhook '{slug}'"))?;
        }
        managed_webhooks.push(slug);
    }

    // Validate loops
    let mut managed_loops = Vec::with_capacity(loops.len());
    for l in &loops {
        let lname =
            normalize_loop_name(&l.name).map_err(|e| (ERR_INVALID_PARAMS, e.to_string()))?;
        let kind = l.kind.trim().to_ascii_lowercase();
        if !NATIVE_LOOP_KINDS.contains(&kind.as_str()) {
            return Err((
                ERR_INVALID_PARAMS,
                format!(
                    "loop '{lname}': invalid kind '{}' (expected one of {:?})",
                    l.kind, NATIVE_LOOP_KINDS
                ),
            ));
        }
        if let Some(ref cron) = l.cron_expr
            && !cron.trim().is_empty()
        {
            lattice_runtime::ParsedCron::parse(cron)
                .map_err(|e| (ERR_INVALID_PARAMS, format!("loop '{lname}': {e}")))?;
        }
        if kind == "file_watch" && matches!(role, ClientRole::Control) {
            validate_control_file_watch_paths(&l.source.watch_paths, &data_dir)
                .map_err(|e| (ERR_INVALID_PARAMS, format!("loop '{lname}': {e}")))?;
        }
        if let Some(ref sq) = l.source.queue {
            let _ = normalize_queue_name(sq.rsplit(':').next().unwrap_or(sq))
                .map_err(|e| (ERR_INVALID_PARAMS, format!("loop '{lname}': {e}")))?;
        }
        if let Some(ref sa) = l.source.adapter {
            let _ = normalize_adapter_name(sa)
                .map_err(|e| (ERR_INVALID_PARAMS, format!("loop '{lname}': {e}")))?;
        }
        managed_loops.push(lname);
    }

    if dry_run {
        return Ok(json!({
            "ok": true,
            "dry_run": true,
            "flow": flow_name,
            "plan": {
                "queues": managed_queues,
                "adapters": managed_adapters,
                "webhooks": managed_webhooks,
                "loops": managed_loops,
                "vault_secrets_verified": vault_secrets_verified,
            }
        }));
    }

    // 4. Phase 2: Transactional Commit (queues -> adapters -> webhooks -> loops -> flow_spec)
    // Track newly created resources so any error in a later phase rolls back all earlier phases
    // cleanly (CRATES-FLOW-H2), and only claim ownership of resources newly created or already
    // owned by this flow (C4).
    let prev_flow = st.get_flow_spec(&flow_name).ok();
    let prev_owned_queues: HashSet<String> = prev_flow
        .as_ref()
        .map(|f| f.managed_queues.iter().cloned().collect())
        .unwrap_or_default();
    let prev_owned_adapters: HashSet<String> = prev_flow
        .as_ref()
        .map(|f| f.managed_adapters.iter().cloned().collect())
        .unwrap_or_default();
    let prev_owned_webhooks: HashSet<String> = prev_flow
        .as_ref()
        .map(|f| f.managed_webhooks.iter().cloned().collect())
        .unwrap_or_default();
    let prev_owned_loops: HashSet<String> = prev_flow
        .as_ref()
        .map(|f| f.managed_loops.iter().cloned().collect())
        .unwrap_or_default();

    let mut applied_queues = Vec::with_capacity(queues.len());
    let mut owned_queues = Vec::with_capacity(queues.len());
    let mut created_queues: Vec<String> = Vec::new();

    let mut applied_adapters = Vec::with_capacity(adapters.len());
    let mut owned_adapters = Vec::with_capacity(adapters.len());
    let mut created_adapters: Vec<String> = Vec::new();

    let mut applied_webhooks = Vec::with_capacity(webhooks.len());
    let mut owned_webhooks = Vec::with_capacity(webhooks.len());
    let mut created_webhooks: Vec<String> = Vec::new();

    let mut applied_loops = Vec::with_capacity(loops.len());
    let mut owned_loops = Vec::with_capacity(loops.len());
    let mut created_loops: Vec<String> = Vec::new();

    let rollback_phase2 = |st: &mut Storage,
                           c_loops: &[String],
                           c_webhooks: &[String],
                           c_adapters: &[String],
                           c_queues: &[String]| {
        for l in c_loops.iter().rev() {
            let _ = st.delete_native_loop(l);
        }
        for w in c_webhooks.iter().rev() {
            let _ = st.delete_webhook(w);
        }
        for a in c_adapters.iter().rev() {
            let _ = st.delete_api_adapter(a);
        }
        for q in c_queues.iter().rev() {
            let _ = st.delete_work_queue(q);
        }
    };

    for q in &queues {
        let qname = normalize_queue_name(&q.name).unwrap_or_else(|_| q.name.clone());
        let existed = st.get_work_queue(&qname).is_ok();
        let created = match st.create_work_queue(q) {
            Ok(c) => c,
            Err(e) => {
                rollback_phase2(
                    &mut st,
                    &created_loops,
                    &created_webhooks,
                    &created_adapters,
                    &created_queues,
                );
                return Err((ERR_INVALID_PARAMS, e.to_string()));
            }
        };
        if !existed {
            created_queues.push(created.name.clone());
        }
        if (!existed || prev_owned_queues.contains(&created.name))
            && !owned_queues.contains(&created.name)
        {
            owned_queues.push(created.name.clone());
        }
        applied_queues.push(created.name);
    }

    for a in &adapters {
        let aname = normalize_adapter_name(&a.name).unwrap_or_else(|_| a.name.clone());
        let existed = st.get_api_adapter(&aname).is_ok();
        let created = match st.upsert_api_adapter(a) {
            Ok(c) => c,
            Err(e) => {
                rollback_phase2(
                    &mut st,
                    &created_loops,
                    &created_webhooks,
                    &created_adapters,
                    &created_queues,
                );
                return Err((ERR_INVALID_PARAMS, e.to_string()));
            }
        };
        if !existed {
            created_adapters.push(created.name.clone());
        }
        if (!existed || prev_owned_adapters.contains(&created.name))
            && !owned_adapters.contains(&created.name)
        {
            owned_adapters.push(created.name.clone());
        }
        applied_adapters.push(created.name);
    }

    for w in &webhooks {
        let slug = normalize_webhook_slug(&w.slug).unwrap_or_else(|_| w.slug.clone());
        let existed = st.get_webhook(&slug).is_ok();
        let created = match st.upsert_webhook(w) {
            Ok(c) => c,
            Err(e) => {
                rollback_phase2(
                    &mut st,
                    &created_loops,
                    &created_webhooks,
                    &created_adapters,
                    &created_queues,
                );
                return Err((ERR_INVALID_PARAMS, e.to_string()));
            }
        };
        if !existed {
            created_webhooks.push(created.slug.clone());
        }
        if (!existed || prev_owned_webhooks.contains(&created.slug))
            && !owned_webhooks.contains(&created.slug)
        {
            owned_webhooks.push(created.slug.clone());
        }
        applied_webhooks.push(created.slug);
    }

    for l in &loops {
        let lname = normalize_loop_name(&l.name).unwrap_or_else(|_| l.name.clone());
        let existed = st.get_native_loop(&lname).is_ok();
        let created = match st.upsert_native_loop(l) {
            Ok(c) => c,
            Err(e) => {
                rollback_phase2(
                    &mut st,
                    &created_loops,
                    &created_webhooks,
                    &created_adapters,
                    &created_queues,
                );
                return Err((ERR_INVALID_PARAMS, e.to_string()));
            }
        };
        if !existed {
            created_loops.push(created.name.clone());
        }
        if (!existed || prev_owned_loops.contains(&created.name))
            && !owned_loops.contains(&created.name)
        {
            owned_loops.push(created.name.clone());
        }
        applied_loops.push(created.name);
    }

    let flow_spec = match st.upsert_flow_spec(&FlowUpsertInput {
        name: flow_name,
        description,
        namespace: flow_namespace,
        owner_seat_id: flow_owner_seat,
        enabled: Some(true),
        manifest,
        managed_queues: owned_queues,
        managed_adapters: owned_adapters,
        managed_webhooks: owned_webhooks,
        managed_loops: owned_loops,
    }) {
        Ok(f) => f,
        Err(e) => {
            rollback_phase2(
                &mut st,
                &created_loops,
                &created_webhooks,
                &created_adapters,
                &created_queues,
            );
            return Err((ERR_INVALID_PARAMS, e.to_string()));
        }
    };

    drop(st);
    state.loop_supervisor.notify_config_changed();

    Ok(json!({
        "ok": true,
        "dry_run": false,
        "flow": flow_spec,
        "applied": {
            "queues": applied_queues,
            "adapters": applied_adapters,
            "webhooks": applied_webhooks,
            "loops": applied_loops,
            "vault_secrets_verified": vault_secrets_verified,
        }
    }))
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_pid_ppid_cmd(line: &str) -> Option<(u32, u32, &str)> {
    let s = line.trim_start();
    let pid_end = s.find(char::is_whitespace)?;
    let p: u32 = s[..pid_end].parse().ok()?;
    let s = s[pid_end..].trim_start();
    let ppid_end = s.find(char::is_whitespace)?;
    let pp: u32 = s[..ppid_end].parse().ok()?;
    let cmd = s[ppid_end..].trim();
    Some((p, pp, cmd))
}

/// Checks whether a live PTY root PID (or one of its descendants) is
/// running `harness_name` (e.g. `opencode`), enabling automatic `seat_id` attribution for
/// shared-daemon harnesses whose plugin runs outside the pane's environment.
#[cfg(target_os = "linux")]
fn pid_runs_harness(pid: u32, harness_name: &str) -> bool {
    let needle = harness_name.to_ascii_lowercase();
    let comm_matches = |p: u32| -> bool {
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{p}/comm"))
            && comm.trim().to_ascii_lowercase().contains(&needle)
        {
            return true;
        }
        if let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{p}/cmdline"))
            && cmdline.to_ascii_lowercase().contains(&needle)
        {
            return true;
        }
        false
    };
    if comm_matches(pid) {
        return true;
    }
    // Check immediate children of the PTY shell via `/proc/<pid>/task/*/children`
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for entry in tasks.flatten() {
            if let Ok(children) = std::fs::read_to_string(entry.path().join("children")) {
                for tok in children.split_whitespace() {
                    if let Ok(cpid) = tok.parse::<u32>()
                        && comm_matches(cpid)
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn pid_runs_harness(pid: u32, harness_name: &str) -> bool {
    let needle = harness_name.to_ascii_lowercase();
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut cmd_map: HashMap<u32, String> = HashMap::new();
    for line in text.lines() {
        if let Some((p, pp, cmd)) = parse_ps_pid_ppid_cmd(line) {
            children_map.entry(pp).or_default().push(p);
            cmd_map.insert(p, cmd.to_ascii_lowercase());
        }
    }
    let mut stack = vec![pid];
    let mut visited = std::collections::HashSet::new();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if cmd_map.get(&cur).is_some_and(|c| c.contains(&needle)) {
            return true;
        }
        if let Some(kids) = children_map.get(&cur) {
            stack.extend(kids.iter().copied());
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn pid_runs_harness(pid: u32, harness_name: &str) -> bool {
    let needle = harness_name.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return false;
    }
    lattice_core::platform::descendant_process_names(pid)
        .into_iter()
        .any(|name| name.to_ascii_lowercase().contains(&needle))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn pid_runs_harness(_pid: u32, _harness_name: &str) -> bool {
    false
}

/// Resolves the active Lattice `seat_id` for a shared-daemon harness (e.g. OpenCode without
/// `--standalone`) by matching live panes running `harness_name`, preferring an exact `cwd` match.
/// Returns `None` if no live Lattice pane is running `harness_name` (avoiding false attribution).
fn resolve_live_harness_seat_id(
    data_dir: &Path,
    pty: &PtyManager,
    harness_name: &str,
    cwd: Option<&str>,
) -> Option<String> {
    let listed = session::list_panes(data_dir, pty);
    let panes = listed.get("panes")?.as_array()?;
    let normalize_cwd = |s: &str| -> String {
        let trimmed = s.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        fs::canonicalize(trimmed)
            .map(|p| p.to_string_lossy().trim_end_matches('/').to_string())
            .unwrap_or_else(|_| trimmed.to_string())
    };
    let target_cwd = cwd.map(normalize_cwd).filter(|s| !s.is_empty());
    let needle = harness_name.to_ascii_lowercase();

    let mut running_matches: Vec<(String, String)> = Vec::new();
    for p in panes {
        if p["alive"].as_bool() != Some(true) {
            continue;
        }
        let Some(seat_id) = p["seat_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let prog_match = p["program"]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains(&needle));
        let proc_match = p["pid"]
            .as_u64()
            .is_some_and(|pid| pid_runs_harness(pid as u32, &needle));
        if prog_match || proc_match {
            let pane_cwd = p["cwd"].as_str().map(normalize_cwd).unwrap_or_default();
            running_matches.push((seat_id.to_string(), pane_cwd));
        }
    }
    if running_matches.is_empty() {
        return None;
    }
    if let Some(ref tcwd) = target_cwd
        && let Some((sid, _)) = running_matches.iter().find(|(_, c)| c == tcwd)
    {
        return Some(sid.clone());
    }
    if running_matches.len() == 1 {
        return Some(running_matches[0].0.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_ipc::ControlClient;

    #[tokio::test]
    async fn end_to_end_daemon_auth_bundle_graph_isolation_and_restart_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Register coding bundle & start passive run (auto_execute: false) to test adapter scope isolation
        let coding_yaml =
            include_str!("../../../documentation/reference/examples/coding.bundle.yaml");
        let reg = cli
            .call("registry.register", json!({ "yaml": coding_yaml }))
            .await
            .unwrap();
        assert_eq!(reg["result"]["bundle_id"], "lattice.coding-pcr");

        let started = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": "/tmp/r" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap();
        let run_id = started["result"]["run_id"].as_str().unwrap().to_string();

        let graph = cli
            .call("bundle.graph.get", json!({ "run_id": run_id }))
            .await
            .unwrap();
        assert_eq!(graph["result"]["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(graph["result"]["cycle_guards"][0]["max_iterations"], 3);

        // Register an adapter instance on Seat `planner` and test strict scope isolation
        let planner_seat = format!("{run_id}:planner");
        let seat_tok = "st_ephemeral_planner_001";
        daemon
            .state
            .store
            .lock()
            .unwrap()
            .register_agent_instance(&planner_seat, "codex", seat_tok)
            .unwrap();

        let mut adapter = ControlClient::connect_raw(&run_dir.join("control.sock"))
            .await
            .unwrap();
        let unauth = adapter.call("system.ping", json!({})).await.unwrap();
        assert_eq!(unauth["error"]["code"], ERR_UNAUTHENTICATED);

        let a_ok = adapter
            .call(
                "auth.hello",
                json!({ "role": "adapter", "seat_id": planner_seat, "seat_token": seat_tok }),
            )
            .await
            .unwrap();
        assert_eq!(a_ok["result"]["authenticated"], true);

        let forbid1 = adapter.call("bundle.start", json!({})).await.unwrap();
        assert_eq!(forbid1["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let forbid2 = adapter
            .call(
                "adapter.hook.event",
                json!({ "seat_id": format!("{run_id}:reviewer"), "event": "completed" }),
            )
            .await
            .unwrap();
        assert_eq!(forbid2["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let polled = adapter.call("mailbox.poll", json!({})).await.unwrap();
        assert_eq!(polled["result"]["messages"].as_array().unwrap().len(), 1);

        adapter
            .call(
                "adapter.transcript.append",
                json!({ "run_id": run_id, "content_text": "Planned implementation with isolated worktree." }),
            )
            .await
            .unwrap();

        let s1 = adapter
            .call(
                "mailbox.send",
                json!({ "message_id": "msg_dedup_test_01", "run_id": run_id, "text": "Clarify spec?" }),
            )
            .await
            .unwrap();
        assert_eq!(s1["result"]["already_recorded"], false);
        let s2 = adapter
            .call(
                "mailbox.send",
                json!({ "message_id": "msg_dedup_test_01", "run_id": run_id, "text": "Clarify spec?" }),
            )
            .await
            .unwrap();
        assert_eq!(s2["result"]["already_recorded"], true);

        // Restart daemon against same data_dir (AT-03)
        drop(cli);
        drop(adapter);
        daemon.shutdown().await;

        let daemon2 = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli2 = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();
        let info = cli2.call("system.info", json!({})).await.unwrap();
        assert!(info["result"]["unacked_outbox_messages"].as_i64().unwrap() >= 2);
        let hits = cli2
            .call(
                "seat.transcript.query",
                json!({ "query": "worktree", "run_id": run_id }),
            )
            .await
            .unwrap();
        assert_eq!(hits["result"]["hits"].as_array().unwrap().len(), 1);

        let cancelled = cli2
            .call("bundle.cancel", json!({ "run_id": run_id }))
            .await
            .unwrap();
        assert_eq!(cancelled["result"]["cancelled_runs"][0], run_id);

        drop(cli2);
        daemon2.shutdown().await;
    }

    #[tokio::test]
    async fn at03_at06_at07_daemon_crash_restart_during_escalation_and_version_pinning() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        let daemon1 = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli1 = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        cli1.call("registry.register_examples", json!({}))
            .await
            .unwrap();

        // Start a run pinned to 1.0.0 that pauses on a clarification escalation
        let start = cli1
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.single-agent-investigate",
                    "version": "1.0.0",
                    "inputs": { "repo": tmp.path().display().to_string(), "question": "Need scope [mock:clarify]" },
                    "harness_override": "mock"
                }),
            )
            .await
            .unwrap();
        let run_id = start["result"]["run_id"].as_str().unwrap().to_string();

        // Register 1.0.1 while run is active -> active run MUST remain pinned to 1.0.0 (AT-07)
        let v2_yaml =
            include_str!("../../../documentation/reference/examples/single-agent.bundle.yaml")
                .replace("version: \"1.0.0\"", "version: \"1.0.1\"");
        cli1.call("registry.register", json!({ "yaml": v2_yaml }))
            .await
            .unwrap();

        let mut esc_id = None;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let escs = cli1
                .call("escalation.list", json!({ "status": "pending" }))
                .await
                .unwrap();
            if let Some(first) = escs["result"]["escalations"].as_array().and_then(|a| a.first()) {
                esc_id = first["record_id"].as_str().map(String::from);
                break;
            }
        }
        let esc_id = esc_id.expect("expected pending escalation before crash");

        // Simulate daemon restart while run is waiting on escalation (AT-03)
        drop(cli1);
        daemon1.shutdown().await;

        let daemon2 = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli2 = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Answer escalation after restart -> daemon resumes run from SQLite checkpoint & completes!
        cli2.call(
            "escalation.respond",
            json!({
                "record_id": esc_id,
                "answer": "Scope is crates/lattice-ipc only.",
                "harness_override": "mock"
            }),
        )
        .await
        .unwrap();

        let mut final_status = String::new();
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let got = cli2
                .call("bundle.get", json!({ "run_id": run_id }))
                .await
                .unwrap();
            final_status = got["result"]["status"].as_str().unwrap_or("").to_string();
            assert_eq!(got["result"]["bundle_version"], "1.0.0");
            if final_status == "completed" {
                break;
            }
        }
        assert_eq!(final_status, "completed");

        // Verify optional modules disabled cleanly (AT-08) + FTS5 search still works
        let info = cli2.call("system.info", json!({})).await.unwrap();
        assert_eq!(info["result"]["optional_modules"]["semantic_memory"], false);
        let hits = cli2
            .call("seat.transcript.query", json!({ "query": "crates", "run_id": run_id }))
            .await
            .unwrap();
        assert!(!hits["result"]["hits"].as_array().unwrap().is_empty());

        drop(cli2);
        daemon2.shutdown().await;
    }

    #[tokio::test]
    async fn settings_update_orchestrator_harness_does_not_deadlock_and_switches_live_pty() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        daemon.register_starter_bundles();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Rapidly switch orchestrator_harness via settings.update (previously self-deadlocked state.store!)
        for target in ["opencode", "mock", "codex", "mock"] {
            let saved = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                cli.call("settings.update", json!({ "orchestrator_harness": target })),
            )
            .await
            .expect("settings.update timed out / deadlocked!")
            .unwrap();
            assert_eq!(saved["result"]["orchestrator_harness"], target);

            // Subsequent store-backed RPCs must remain immediately responsive
            let runs = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                cli.call("bundle.list", json!({ "limit": 5 })),
            )
            .await
            .expect("bundle.list blocked after settings.update!")
            .unwrap();
            assert!(runs["result"]["runs"].is_array());
        }

        // Wait briefly for the background mock PTY spawn to come alive
        let mut alive = false;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            let st = cli.call("orchestrator.status", json!({})).await.unwrap();
            if st["result"]["harness"] == "mock" && st["result"]["pty_alive"] == true {
                alive = true;
                break;
            }
        }
        assert!(alive, "expected mock Orchestrator PTY to become alive after settings.update");

        daemon.state.pty.kill_all();
        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn default_bundle_import_export_and_catalog_clear_work_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        daemon.register_starter_bundles();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. Export bundle YAML cleanly
        let exp = cli
            .call(
                "registry.export",
                json!({ "bundle_id": "lattice.single-agent-investigate" }),
            )
            .await
            .unwrap();
        assert!(exp["result"]["yaml"].as_str().unwrap().contains("lattice.single-agent-investigate"));

        // 2. Set default bundle and verify bundle.start works WITHOUT specifying bundle_id!
        let set_def = cli
            .call(
                "registry.set_default",
                json!({ "bundle_id": "lattice.single-agent-investigate" }),
            )
            .await
            .unwrap();
        assert_eq!(
            set_def["result"]["default_bundle"],
            "lattice.single-agent-investigate"
        );

        let started = cli
            .call(
                "bundle.start",
                json!({
                    "inputs": { "repo": ".", "question": "default bundle test" },
                    "harness_override": "mock",
                    "auto_execute": false
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            started["result"]["bundle_id"],
            "lattice.single-agent-investigate"
        );
        assert_eq!(started["result"]["used_default_bundle"], true);

        // 3. Deleting without force returns CONFLICT while run exists; force=true cascades & clears default
        let conflict = cli
            .call(
                "registry.delete",
                json!({ "bundle_id": "lattice.single-agent-investigate", "force": false }),
            )
            .await
            .unwrap();
        assert!(conflict.get("error").is_some());

        let cleared = cli
            .call("registry.clear", json!({ "force": true }))
            .await
            .unwrap();
        assert_eq!(cleared["result"]["deleted_bundles"].as_array().unwrap().len(), 3);

        let listed = cli.call("registry.list", json!({})).await.unwrap();
        assert!(listed["result"]["bundles"].as_array().unwrap().is_empty());
        assert!(listed["result"]["default_bundle"].is_null());

        // 4. Register custom inference endpoint & named harness profile (`codex-local`), verify resolution & deletion guards
        let ep = cli
            .call(
                "endpoint.upsert",
                json!({
                    "id": "local-gw",
                    "label": "Local Gateway",
                    "base_url": "https://gateway.local/v1",
                    "wire_api": "responses",
                    "api_key_env": "LOCAL_GW_API_KEY",
                    "provider_name": "local-gw"
                }),
            )
            .await
            .unwrap();
        assert_eq!(ep["result"]["id"], "local-gw");

        let hp = cli
            .call(
                "harness.upsert",
                json!({
                    "name": "codex-local",
                    "provider": "codex",
                    "auth_mode": "endpoint",
                    "endpoint_id": "local-gw",
                    "model": "gpt-6.2-astra",
                    "native_profile": "local-gw"
                }),
            )
            .await
            .unwrap();
        assert_eq!(hp["result"]["name"], "codex-local");

        // Deleting endpoint while referenced by harness profile returns CONFLICT
        let ep_conflict = cli
            .call("endpoint.delete", json!({ "id": "local-gw" }))
            .await
            .unwrap();
        assert!(ep_conflict.get("error").is_some());

        // Verify build_interactive_pty_command emits both `-p local-gw` and inline `-c model_provider="local-gw"`
        let resolved = daemon.state.store.lock().unwrap().resolve_harness("codex-local").unwrap();
        let pty_cmd = build_interactive_pty_command(&resolved, std::path::Path::new("."), None, None, true, None).unwrap();
        assert_eq!(
            Path::new(&pty_cmd.program).file_name().and_then(|n| n.to_str()),
            Some("codex"),
            "unexpected resolved codex program: {}",
            pty_cmd.program
        );
        assert!(pty_cmd.args.contains(&"-p".to_string()));
        assert!(pty_cmd.args.iter().any(|a| a.contains("model_provider=\"local-gw\"")));
        assert!(pty_cmd.args.iter().any(|a| a.contains("env_key=\"LOCAL_GW_API_KEY\"")));

        // Subscription profile scrubs OPENAI_BASE_URL cleanly
        let sub = daemon.state.store.lock().unwrap().resolve_harness("codex").unwrap();
        let sub_cmd = build_interactive_pty_command(&sub, std::path::Path::new("."), None, None, true, None).unwrap();
        assert!(sub_cmd.env_remove.contains(&"OPENAI_BASE_URL".to_string()));

        let del_hp = cli
            .call("harness.delete", json!({ "name": "codex-local" }))
            .await
            .unwrap();
        assert_eq!(del_hp["result"]["deleted"], true);
        let del_ep = cli
            .call("endpoint.delete", json!({ "id": "local-gw" }))
            .await
            .unwrap();
        assert_eq!(del_ep["result"]["deleted"], true);

        drop(cli);
        daemon.shutdown().await;
    }

    #[test]
    fn port_validation_blocks_privileged_port_22_and_low_ports_for_non_root() {
        // Port 22 is NEVER allowed (even if root!) so Lattice never collides with or auto-starts sshd.
        assert!(validate_unprivileged_port(22, false).is_err());
        assert!(validate_unprivileged_port(22, true).is_err());
        assert!(validate_unprivileged_port(0, false).is_err());
        assert!(validate_unprivileged_port(80, false).is_err());
        assert!(validate_unprivileged_port(443, false).is_err());
        assert!(validate_unprivileged_port(1023, false).is_err());
        assert_eq!(validate_unprivileged_port(1024, false).unwrap(), 1024);
        assert_eq!(
            validate_unprivileged_port(DEFAULT_TRANSPORT_PORT, false).unwrap(),
            3478
        );
        assert_eq!(validate_unprivileged_port(8080, false).unwrap(), 8080);
    }

    #[test]
    fn transport_resolution_defaults_to_tailcat_and_enforces_single_active_transport() {
        // Default: Tailcat ON, SSH OFF
        assert_eq!(
            resolve_transport(false, false, false, false).unwrap(),
            DaemonTransport::Tailcat
        );
        // Explicit --tailcat
        assert_eq!(
            resolve_transport(true, false, false, false).unwrap(),
            DaemonTransport::Tailcat
        );
        // Explicit --ssh (and --ssh --no-tailcat): SSH ON, Tailcat OFF
        assert_eq!(
            resolve_transport(false, true, false, false).unwrap(),
            DaemonTransport::Ssh
        );
        assert_eq!(
            resolve_transport(false, true, true, false).unwrap(),
            DaemonTransport::Ssh
        );
        // TUI-only / --no-tailcat alone: zero remote transports
        assert_eq!(
            resolve_transport(false, false, false, true).unwrap(),
            DaemonTransport::TuiOnly
        );
        assert_eq!(
            resolve_transport(false, false, true, false).unwrap(),
            DaemonTransport::TuiOnly
        );
        // Mutually exclusive combinations strictly rejected!
        assert!(resolve_transport(true, true, false, false).is_err());
        assert!(resolve_transport(true, false, true, false).is_err());
        assert!(resolve_transport(true, false, false, true).is_err());
        assert!(resolve_transport(false, true, false, true).is_err());
    }

    #[tokio::test]
    async fn trace_ingest_redaction_7day_rolloff_and_otlp_forwarding() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        // Spin up a tiny mock loopback Jaeger/Langfuse OTLP receiver to verify forwarding end-to-end
        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let received_otlp = Arc::new(Mutex::new(Vec::<String>::new()));
        let recv_clone = received_otlp.clone();
        let mock_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut s, _)) = mock_listener.accept().await {
                let mut buf = vec![0u8; 16384];
                if let Ok(n) = s.read(&mut buf).await {
                    recv_clone
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                }
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await;
            }
        });

        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Configure forwarding to our mock collector + attempt retention > 7d (must clamp to 7!)
        let upd = cli
            .call(
                "settings.update",
                json!({
                    "trace_retention_days": 30,
                    "otlp_export_enabled": true,
                    "otlp_export_preset": "jaeger",
                    "otlp_export_endpoint": format!("http://127.0.0.1:{mock_port}/v1/traces"),
                    "otlp_export_headers": "Authorization=Basic dGVzdDp0b2tlbg==",
                }),
            )
            .await
            .unwrap();
        assert_eq!(upd["result"]["trace_retention_days"], 7);

        // Normalize a Claude hook payload containing a secret token (must be redacted!)
        let hook_params = trace_bridge::normalize_hook_payload(
            "claude",
            Some("PostToolUse"),
            Some("mv48v:w1:t1:p1"),
            r#"{"session_id":"sess_abc","tool_name":"Bash","duration_ms":85,"usage":{"input_tokens":420,"output_tokens":95},"tool_input":{"cmd":"curl -H 'Authorization: Bearer sk-ant-secret1234567890'"}}"#,
        );
        let ing = cli.call("trace.ingest", hook_params).await.unwrap();
        assert_eq!(ing["result"]["forwarded"], true);
        let span_id = ing["result"]["span_id"].as_str().unwrap().to_string();
        assert!(span_id.starts_with("sp_"));

        // Verify filtered trace.list + secret redaction + seat correlation
        let listed = cli
            .call(
                "trace.list",
                json!({ "harness": "claude", "seat_id": "mv48v:w1:t1:p1", "query": "Bash" }),
            )
            .await
            .unwrap();
        let traces = listed["result"]["traces"].as_array().unwrap();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0]["harness"], "claude");
        assert_eq!(traces[0]["input_tokens"], 420);
        assert!(!traces[0]["attributes"].to_string().contains("secret1234567890"));
        assert!(traces[0]["attributes"].to_string().contains("[REDACTED]"));

        // Wait briefly for async OTLP forwarder to hit our mock Jaeger endpoint
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), mock_task).await;
        assert!(!received_otlp.lock().unwrap().is_empty());
        let raw_http = &received_otlp.lock().unwrap()[0];
        assert!(raw_http.contains("POST /v1/traces HTTP/1.1"));
        assert!(raw_http.contains("Authorization: Basic dGVzdDp0b2tlbg=="));
        assert!(raw_http.contains("resourceSpans"));
        assert!(!raw_http.contains("secret1234567890"));

        // Verify trace.status does NOT leak raw export headers
        let status = cli.call("trace.status", json!({})).await.unwrap();
        assert_eq!(status["result"]["max_retention_days"], 7);
        assert_eq!(status["result"]["otlp_export"]["has_headers"], true);
        assert!(!status["result"].to_string().contains("dGVzdDp0b2tlbg=="));

        // Verify trace.prune works cleanly
        let pruned = cli
            .call("trace.prune", json!({ "retention_days": 99 }))
            .await
            .unwrap();
        assert_eq!(pruned["result"]["retention_days"], 7);
        assert_eq!(pruned["result"]["max_retention_days"], 7);

        // Verify `trace.prune { all: true }` and `trace.purge` delete all traces to 0
        let purged = cli
            .call("trace.prune", json!({ "all": true }))
            .await
            .unwrap();
        assert_eq!(purged["result"]["purged"], true);
        assert_eq!(purged["result"]["remaining"], 0);
        assert!(purged["result"]["pruned"].as_u64().unwrap_or(0) >= 1);
        let purged2 = cli.call("trace.purge", json!({})).await.unwrap();
        assert_eq!(purged2["result"]["purged"], true);
        assert_eq!(purged2["result"]["remaining"], 0);
        assert_eq!(purged2["result"]["pruned"], 0);

        // Verify system.update.status returns expected schema fields
        let upd_status = cli.call("system.update.status", json!({})).await.unwrap();
        assert_eq!(upd_status["result"]["current_version"], updater::CURRENT_VERSION);
        assert_eq!(upd_status["result"]["current_revision"], updater::CURRENT_REVISION);
        assert_eq!(upd_status["result"]["phase"], "idle");
        assert!(updater::is_semver_newer("0.2.0", "0.1.0"));
        assert!(updater::is_semver_newer("v1.0.0", "0.9.9"));
        assert!(!updater::is_semver_newer("0.1.0", "0.1.0"));
        assert!(!updater::is_semver_newer("0.0.9", "0.1.0"));

        // Verify atomic rollback helper restores previous executable cleanly
        #[cfg(unix)]
        {
            let bin_dir = tmp.path().join("bin");
            fs::create_dir_all(&bin_dir).unwrap();
            let live_bin = bin_dir.join("lattice");
            let bak_bin = updater::backup_path_for(&live_bin);
            fs::write(&live_bin, "#!/bin/sh\necho broken\nexit 1\n").unwrap();
            fs::write(&bak_bin, "#!/bin/sh\necho 'lattice 0.1.0'\n").unwrap();
            fs::set_permissions(&live_bin, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&bak_bin, fs::Permissions::from_mode(0o755)).unwrap();
            let rb = updater::rollback_binary(Some(&live_bin), false).unwrap();
            assert!(rb.contains("rolled back"));
            assert!(fs::read_to_string(&live_bin).unwrap().contains("lattice 0.1.0"));
        }

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn agy_pre_post_pairing_transcript_enrichment_seat_alias_and_cost_pricing() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        // Create a realistic AGY transcript.jsonl fixture matching exact Antigravity CLI format
        let transcript_file = tmp.path().join("transcript.jsonl");
        let transcript_jsonl = concat!(
            r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nFix the cost tracker\n</USER_REQUEST>"}"#, "\n",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-high","input_tokens":10000,"cache_read_tokens":200000,"output_tokens":450,"tool_calls":[{"name":"run_command"}]}"#, "\n",
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-high","input_tokens":2000,"cache_read_tokens":210000,"output_tokens":550,"content":"Cost tracker fixed and verified."}"#, "\n"
        );
        fs::write(&transcript_file, transcript_jsonl).unwrap();

        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. PreInvocation on pane-x3m (no conversationId passed -> paired via seat_id + harness)
        let pre = trace_bridge::normalize_hook_payload(
            "agy",
            Some("PreInvocation"),
            Some("pane-x3m"),
            r#"{"cwd":"/home/jacksonjray"}"#,
        );
        let pre_res = cli.call("trace.ingest", pre).await.unwrap();
        let pre_trace_id = pre_res["result"]["trace_id"].as_str().unwrap().to_string();
        let pre_span_id = pre_res["result"]["span_id"].as_str().unwrap().to_string();

        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // 2. PreToolUse -> PostToolUse inside the same turn
        let pre_tool = trace_bridge::normalize_hook_payload(
            "agy",
            Some("PreToolUse"),
            Some("pane-x3m"),
            r#"{"toolName":"run_command","toolInput":{"cmd":"cargo test"}}"#,
        );
        let pt_res = cli.call("trace.ingest", pre_tool).await.unwrap();
        assert_eq!(pt_res["result"]["trace_id"], pre_trace_id);

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let post_tool = trace_bridge::normalize_hook_payload(
            "agy",
            Some("PostToolUse"),
            Some("pane-x3m"),
            r#"{"toolName":"run_command","toolOutput":"ok"}"#,
        );
        let post_t_res = cli.call("trace.ingest", post_tool).await.unwrap();
        assert_eq!(post_t_res["result"]["trace_id"], pre_trace_id);
        assert!(post_t_res["result"]["latency_ms"].as_i64().unwrap_or(0) >= 5);

        // 3. PostInvocation referencing transcriptPath -> enriches model, tokens, cache, prompt, output & cost
        let post_stdin = json!({
            "conversationId": "conv_live_123",
            "transcriptPath": transcript_file.display().to_string(),
            "cwd": "/home/jacksonjray"
        })
        .to_string();
        let post = trace_bridge::normalize_hook_payload(
            "agy",
            Some("PostInvocation"),
            Some("pane-x3m"),
            &post_stdin,
        );
        let post_res = cli.call("trace.ingest", post).await.unwrap();
        assert_eq!(post_res["result"]["trace_id"], pre_trace_id);
        assert_eq!(post_res["result"]["parent_span_id"], pre_span_id);
        assert!(post_res["result"]["latency_ms"].as_i64().unwrap_or(0) >= 15);
        assert!(post_res["result"]["cost_usd"].as_f64().unwrap_or(0.0) > 0.0);

        // 4. Query trace.list using machine-qualified alias `mv48v:wvrg:tq8z:px3m` (must match `pane-x3m`!)
        let listed = cli
            .call("trace.list", json!({ "seat_id": "mv48v:wvrg:tq8z:px3m" }))
            .await
            .unwrap();
        let traces = listed["result"]["traces"].as_array().unwrap();
        assert_eq!(traces.len(), 4);
        let post_span = traces
            .iter()
            .find(|t| t["name"] == "agy.PostInvocation")
            .unwrap();
        assert_eq!(post_span["trace_id"], pre_trace_id);
        assert_eq!(post_span["model"], "gemini-4-neon-high");
        assert_eq!(post_span["input_tokens"], 12000);
        assert_eq!(post_span["cache_read_tokens"], 410000);
        assert_eq!(post_span["output_tokens"], 1000);
        assert_eq!(post_span["prompt"], "Fix the cost tracker");
        assert_eq!(post_span["output"], "Cost tracker fixed and verified.");
        assert!(post_span["cost_usd"].as_f64().unwrap() > 0.05);

        // Verify PreInvocation & PreToolUse parent spans were updated from `running` -> `ok` in DB
        let pre_span = traces
            .iter()
            .find(|t| t["name"] == "agy.PreInvocation")
            .unwrap();
        assert_eq!(pre_span["status"], "ok");
        assert!(pre_span["latency_ms"].as_i64().unwrap_or(0) >= 15);
        for t in traces.iter().filter(|t| t["kind"] == "tool") {
            assert_eq!(t["status"], "ok", "tool span stuck in running: {t}");
        }

        // 5. Verify metrics.summary includes total cost_usd & by_harness cost_usd
        let summary = cli.call("metrics.summary", json!({})).await.unwrap();
        assert!(summary["result"]["totals"]["cost_usd"].as_f64().unwrap() > 0.05);
        let agy_row = summary["result"]["by_harness"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["harness"] == "agy")
            .unwrap();
        assert!(agy_row["cost_usd"].as_f64().unwrap() > 0.05);

        // 6. Verify 1:1 2025-2026 model pricing table matches Web UI model-pricing.ts
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("big-pickle"), None),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("claude-fable-5.2"), None),
            (8.0, 0.2, 10.0, 40.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("claude-opus-5.5"), None),
            (4.0, 0.2, 5.0, 20.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("gpt-6.3-astra"), None),
            (8.0, 0.4, 8.0, 40.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("gemini-4-neon-high"), None),
            (3.0, 0.3, 3.0, 15.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("gemini-4-carbon"), None),
            (4.0, 0.4, 4.0, 20.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("grok-4.6"), None),
            (2.0, 0.5, 2.0, 6.0)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("deepseek-r1"), None),
            (0.55, 0.14, 0.55, 2.19)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("qwen3-coder"), None),
            (0.3, 0.06, 0.3, 1.2)
        );
        assert_eq!(
            trace_bridge::lookup_model_pricing(Some("kimi-k2"), None),
            (0.6, 0.15, 0.6, 2.5)
        );

        // 7. Verify trace.enable handles unknown harness cleanly
        let bad_en = cli
            .call("trace.enable", json!({ "harness": "nonexistent_harness_xyz" }))
            .await
            .unwrap();
        assert_eq!(bad_en["result"]["ok"], false);
        assert_eq!(bad_en["result"]["errors"].as_array().unwrap().len(), 1);

        drop(cli);
        daemon.shutdown().await;
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            unsafe {
                std::env::set_var(key, val);
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(ref prev) = self.prev {
                    std::env::set_var(self.key, prev);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    #[tokio::test]
    async fn daemon_mtls_required_disables_unix_sockets_and_serves_tls13_control_and_hot_reload() {
        use lattice_ipc::x509::{KeyAlg, init_pki_dir, issue_to_dir};

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let tls_dir = tmp.path().join("tls");

        let pki = init_pki_dir(&tls_dir, "mtls-test", 365, 30, KeyAlg::P256, false).unwrap();

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions {
                enabled: true,
                required: true,
                tls_dir: Some(tls_dir.clone()),
                ..Default::default()
            },
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();

        // 1. Plain Unix sockets MUST NOT exist when mtls_required == true
        assert!(
            !run_dir.join("control.sock").exists(),
            "control.sock must not be created when mtls_required=true"
        );
        assert!(
            !run_dir.join("pty.sock").exists(),
            "pty.sock must not be created when mtls_required=true"
        );

        // 2. mtls.json MUST exist with strict 0o600 permissions
        let mtls_json_path = run_dir.join("mtls.json");
        assert!(mtls_json_path.exists(), "mtls.json must exist");
        let mode = fs::symlink_metadata(&mtls_json_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "mtls.json must have 0600 permissions");
        let disc = load_mtls_discovery(&run_dir).expect("mtls.json should load cleanly");
        assert!(disc.enabled);
        assert!(disc.required);
        assert!(!disc.unix_sockets_enabled);
        assert!(disc.control_tls_port > 0);
        assert!(disc.pty_tls_port > 0);
        assert_eq!(disc.ca_fingerprint_sha256, pki.ca_fingerprint_sha256);
        assert_eq!(disc.daemon_cert_fingerprint_sha256, pki.daemon_fingerprint_sha256);

        // 3. Connect over TLS 1.3 mTLS via ControlClient::connect_and_auth_cli
        let _tls_env_guard = EnvVarGuard::set("LATTICE_TLS_DIR", tls_dir.to_str().unwrap());
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .expect("ControlClient must connect over TLS 1.3 mTLS");

        let info = cli.call("system.info", json!({})).await.unwrap();
        assert_eq!(info["result"]["mtls"]["enabled"], true);
        assert_eq!(info["result"]["mtls"]["required"], true);
        assert_eq!(info["result"]["mtls"]["active_unix_sockets"], false);
        assert_eq!(info["result"]["webhooks"]["enabled"], true);
        assert!(info["result"]["loops"]["machine_id"].is_string());

        // Local loopback mTLS CLI can mutate policy.set / policy.reset when mtls_required == true
        let pol_set = cli
            .call(
                "policy.set",
                json!({ "feature": "files_write", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(pol_set["result"]["policy"]["files_write"], false);
        let pol_reset = cli.call("policy.reset", json!({})).await.unwrap();
        assert_eq!(pol_reset["result"]["policy"]["files_write"], true);

        let st1 = cli.call("tls.status", json!({})).await.unwrap();
        assert_eq!(st1["result"]["enabled"], true);
        assert_eq!(st1["result"]["required"], true);
        assert_eq!(st1["result"]["active_unix_sockets"], false);
        assert_eq!(
            st1["result"]["ca_fingerprint_sha256"],
            pki.ca_fingerprint_sha256
        );
        let initial_fp = st1["result"]["server_fingerprint_sha256"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(initial_fp, pki.daemon_fingerprint_sha256);
        assert!(
            !st1.to_string().contains("BEGIN PRIVATE KEY"),
            "tls.status must NEVER expose private key bytes"
        );

        // 4. Rotate daemon leaf cert on disk & hot-reload over the existing TLS connection!
        let rotated = issue_to_dir(
            &tls_dir,
            "daemon",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::P256,
            &tls_dir,
        )
        .unwrap();
        assert_ne!(rotated.fingerprint_sha256, initial_fp);

        let reloaded = cli.call("tls.reload", json!({})).await.unwrap();
        assert_eq!(reloaded["result"]["reloaded"], true);
        assert_eq!(
            reloaded["result"]["server_fingerprint_sha256"],
            rotated.fingerprint_sha256
        );
        assert!(reloaded["result"]["last_reloaded_at"].is_string());

        let disc_after = load_mtls_discovery(&run_dir).unwrap();
        assert_eq!(
            disc_after.daemon_cert_fingerprint_sha256,
            rotated.fingerprint_sha256
        );

        // 5. Open a brand-new TLS 1.3 mTLS connection after rotation & verify it works cleanly!
        let mut cli2 = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .expect("new ControlClient connection after tls.reload must succeed");
        let ping = cli2.call("system.ping", json!({})).await.unwrap();
        assert_eq!(ping["result"]["ok"], true);
        let st2 = cli2.call("tls.status", json!({})).await.unwrap();
        assert_eq!(
            st2["result"]["server_fingerprint_sha256"],
            rotated.fingerprint_sha256
        );

        drop(cli2);
        drop(cli);
        daemon.shutdown().await;

        assert!(
            !mtls_json_path.exists(),
            "mtls.json must be removed cleanly on daemon shutdown"
        );
    }

    #[tokio::test]
    async fn daemon_automation_rpcs_flow_apply_loop_run_webhook_test_and_msg_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. Raw plaintext secrets in flow manifest MUST be rejected before any writes!
        let bad_yaml = r#"
name: insecure-flow
description: should fail
queues:
  - name: insecure-q
adapters:
  - name: bad-api
    url: https://example.com/api
    api_key: sk-live-plaintext-forbidden
"#;
        let bad_flow = cli
            .call("flow.apply", json!({ "manifest_yaml": bad_yaml }))
            .await
            .unwrap();
        assert_eq!(bad_flow["error"]["code"], ERR_INVALID_PARAMS);
        assert!(
            bad_flow["error"]["message"]
                .as_str()
                .unwrap()
                .contains("plaintext secret")
        );
        // Verify zero side effects
        let qs_empty = cli.call("queue.list", json!({})).await.unwrap();
        assert!(qs_empty["result"]["queues"].as_array().unwrap().is_empty());

        // 2. Dry-run flow.apply validates cleanly without writing
        let flow_yaml = r#"
name: triage-flow
description: Relay jobs from flow-in to flow-out
queues:
  - name: flow-in
    max_depth: 500
    default_ttl_ms: 600000
  - name: flow-out
    max_depth: 500
loops:
  - name: flow-relay
    kind: queue_consumer
    enabled: false
    interval_ms: 5000
    source:
      queue: flow-in
    action:
      kind: queue_push
      target_queue: flow-out
      job_type: relayed.item
"#;
        let dry = cli
            .call(
                "flow.apply",
                json!({ "manifest_yaml": flow_yaml, "dry_run": true }),
            )
            .await
            .unwrap();
        assert_eq!(dry["result"]["ok"], true);
        assert_eq!(dry["result"]["dry_run"], true);
        assert_eq!(dry["result"]["plan"]["queues"], json!(["flow-in", "flow-out"]));
        assert_eq!(dry["result"]["plan"]["loops"], json!(["flow-relay"]));
        let loops_before = cli.call("loop.list", json!({})).await.unwrap();
        assert!(loops_before["result"]["loops"].as_array().unwrap().is_empty());

        // 3. Commit flow.apply -> creates queues, loop, and flow spec
        let committed = cli
            .call(
                "flow.apply",
                json!({ "manifest_yaml": flow_yaml, "dry_run": false }),
            )
            .await
            .unwrap();
        assert_eq!(committed["result"]["ok"], true);
        assert_eq!(committed["result"]["dry_run"], false);
        assert_eq!(committed["result"]["flow"]["name"], "triage-flow");

        let flow_list = cli.call("flow.list", json!({})).await.unwrap();
        assert_eq!(flow_list["result"]["total"], 1);

        // 4. Push job into flow-in, run loop.run_now, verify relayed to flow-out + loop.logs recorded!
        let pushed = cli
            .call(
                "queue.push",
                json!({
                    "queue": "flow-in",
                    "job_type": "ticket.new",
                    "payload": { "ticket": "T-42", "severity": "high" },
                    "ttl_ms": 120000
                }),
            )
            .await
            .unwrap();
        assert!(pushed["result"]["job"]["job_id"].is_string());

        let ran = cli
            .call(
                "loop.run_now",
                json!({ "name": "flow-relay", "dry_run": false }),
            )
            .await
            .unwrap();
        assert_eq!(ran["result"]["processed"], 1);

        let peeked = cli
            .call("queue.peek", json!({ "queue": "flow-out", "limit": 10 }))
            .await
            .unwrap();
        assert_eq!(peeked["result"]["count"], 1);
        assert_eq!(peeked["result"]["jobs"][0]["payload"]["ticket"], "T-42");

        let logs = cli
            .call("loop.logs", json!({ "name": "flow-relay", "limit": 10 }))
            .await
            .unwrap();
        assert!(logs["result"]["total"].as_u64().unwrap() >= 1);

        // 5. Webhook create (missing secret fails, then valid Vault secret succeeds) + webhook.test
        let missing_sec_wh = cli
            .call(
                "webhook.create",
                json!({
                    "slug": "gh-hook",
                    "auth_mode": "hmac_sha256",
                    "secret_name": "nonexistent-wh-sec",
                    "target_queue": "flow-in"
                }),
            )
            .await
            .unwrap();
        assert_eq!(missing_sec_wh["error"]["code"], ERR_NOT_FOUND);

        cli.call(
            "vault.set",
            json!({ "name": "wh-test-sec", "kind": "webhook_secret", "value": "super_secret_hmac" }),
        )
        .await
        .unwrap();

        let wh_created = cli
            .call(
                "webhook.create",
                json!({
                    "slug": "gh-hook",
                    "auth_mode": "hmac_sha256",
                    "auth_format": "github",
                    "secret_name": "wh-test-sec",
                    "target_queue": "flow-in",
                    "job_type": "github.push"
                }),
            )
            .await
            .unwrap();
        assert_eq!(wh_created["result"]["webhook"]["slug"], "gh-hook");

        let wh_dry = cli
            .call(
                "webhook.test",
                json!({
                    "slug": "gh-hook",
                    "payload": { "ref": "refs/heads/main" },
                    "dry_run": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(wh_dry["result"]["ok"], true);
        assert_eq!(wh_dry["result"]["dry_run"], true);
        assert_eq!(wh_dry["result"]["would_enqueue"], 1);

        let wh_live = cli
            .call(
                "webhook.test",
                json!({
                    "slug": "gh-hook",
                    "payload": { "ref": "refs/heads/main", "sha": "abc123" },
                    "dry_run": false
                }),
            )
            .await
            .unwrap();
        assert_eq!(wh_live["result"]["ok"], true);
        assert_eq!(wh_live["result"]["enqueued"], 1);

        let wh_status = cli.call("webhook.status", json!({})).await.unwrap();
        assert_eq!(wh_status["result"]["enabled"], true);
        assert!(wh_status["result"]["port"].as_u64().unwrap() > 0);

        // 6. Durable agent messaging: msg.send -> msg.inbox -> msg.reply -> msg.list -> msg.ack
        let sent = cli
            .call(
                "msg.send",
                json!({
                    "from_seat": "seat-alpha",
                    "to_seat": "seat-beta",
                    "reply_to_seat": "seat-alpha",
                    "correlation_id": "corr-42",
                    "body": "Please review PR #42",
                    "priority": 10,
                    "ttl_ms": 600000,
                    "require_idle": true
                }),
            )
            .await
            .unwrap();
        let orig_msg_id = sent["result"]["msg_id"].as_str().unwrap().to_string();
        assert!(orig_msg_id.starts_with("am_"));

        let beta_inbox = cli
            .call("msg.inbox", json!({ "seat_id": "seat-beta", "limit": 10 }))
            .await
            .unwrap();
        assert_eq!(beta_inbox["result"]["total"], 1);
        assert_eq!(beta_inbox["result"]["messages"][0]["msg_id"], orig_msg_id);

        let reply = cli
            .call(
                "msg.reply",
                json!({
                    "in_reply_to": orig_msg_id,
                    "from_seat": "seat-beta",
                    "body": "LGTM, approved!"
                }),
            )
            .await
            .unwrap();
        assert_eq!(reply["result"]["correlation_id"], "corr-42");
        assert_eq!(reply["result"]["message"]["to_target"], "seat-alpha");
        let reply_msg_id = reply["result"]["msg_id"].as_str().unwrap().to_string();

        let thread = cli
            .call("msg.list", json!({ "correlation_id": "corr-42", "limit": 20 }))
            .await
            .unwrap();
        assert_eq!(thread["result"]["total"], 2);

        let acked = cli
            .call(
                "msg.ack",
                json!({
                    "msg_id": reply_msg_id,
                    "seat_id": "seat-alpha",
                    "result": { "seen": true }
                }),
            )
            .await
            .unwrap();
        assert_eq!(acked["result"]["acked"], true);
        assert_eq!(acked["result"]["message"]["status"], "acked");

        // 7. Cascade delete flow removes flow, managed loop, and managed queues cleanly
        let deleted = cli
            .call(
                "flow.delete",
                json!({ "name": "triage-flow", "cascade": true }),
            )
            .await
            .unwrap();
        assert_eq!(deleted["result"]["deleted"], true);
        assert_eq!(deleted["result"]["deleted_resources"]["loops"], json!(["flow-relay"]));
        assert_eq!(
            deleted["result"]["deleted_resources"]["queues"],
            json!(["flow-in", "flow-out"])
        );
        let loops_after = cli.call("loop.list", json!({})).await.unwrap();
        assert!(loops_after["result"]["loops"].as_array().unwrap().is_empty());

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn daemon_scoped_adapter_role_can_create_own_namespace_queue_and_is_blocked_from_vault_and_other_seats() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        daemon.register_starter_bundles();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Start passive run so we have a real run_id & seats (`{run_id}:planner`, `{run_id}:reviewer`)
        let started = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": tmp.path().display().to_string(), "requirements": "scope test" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap();
        let run_id = started["result"]["run_id"].as_str().unwrap().to_string();
        let planner_seat = format!("{run_id}:planner");
        let seat_tok = "st_scoped_adapter_planner_99";
        daemon
            .state
            .store
            .lock()
            .unwrap()
            .register_agent_instance(&planner_seat, "mock", seat_tok)
            .unwrap();

        // Host control creates: a control_only queue, a shared queue, another seat's queue, a vault secret, and a locked adapter
        cli.call(
            "queue.create",
            json!({ "name": "host-control-only", "control_only": true }),
        )
        .await
        .unwrap();
        cli.call("queue.create", json!({ "name": "shared-work" }))
            .await
            .unwrap();
        cli.call("queue.create", json!({ "name": "agent:reviewer:private" }))
            .await
            .unwrap();
        cli.call(
            "vault.set",
            json!({ "name": "host-only-sec", "value": "top_secret_value" }),
        )
        .await
        .unwrap();
        cli.call(
            "adapter.create",
            json!({
                "name": "locked-admin-api",
                "url": "https://example.com/admin",
                "allow_adapter_invoke": false
            }),
        )
        .await
        .unwrap();

        // Connect as scoped ClientRole::Adapter for `planner`
        let planner_slug = canonical_seat_slug(&planner_seat);
        let own_q_name = format!("agent:{planner_slug}:work");
        let own_loop_name = format!("agent:{planner_slug}:relay");
        let mut adapter = ControlClient::connect_adapter(&run_dir, &planner_seat, seat_tok)
            .await
            .unwrap();

        // 1. Adapter CAN create, push, pull, ack its own namespace queue `agent:<slug>:work`
        let own_q = adapter
            .call(
                "queue.create",
                json!({ "name": own_q_name, "max_depth": 100 }),
            )
            .await
            .unwrap();
        assert_eq!(own_q["result"]["queue"]["name"], own_q_name);
        assert_eq!(own_q["result"]["queue"]["owner_seat_id"], planner_seat);
        assert_eq!(own_q["result"]["queue"]["control_only"], false);

        let p_own = adapter
            .call(
                "queue.push",
                json!({ "queue": own_q_name, "payload": { "task": "subtask-1" } }),
            )
            .await
            .unwrap();
        let job_id = p_own["result"]["job"]["job_id"].as_str().unwrap().to_string();

        let pulled = adapter
            .call("queue.pull", json!({ "queue": own_q_name, "limit": 1 }))
            .await
            .unwrap();
        assert_eq!(pulled["result"]["count"], 1);
        assert_eq!(pulled["result"]["jobs"][0]["job_id"], job_id);

        let acked = adapter
            .call("queue.ack", json!({ "queue": own_q_name, "job_id": job_id }))
            .await
            .unwrap();
        assert_eq!(acked["result"]["job"]["status"], "completed");

        // 2. Adapter CAN push/pull shared host queue, but CANNOT delete shared host queue
        let p_shared = adapter
            .call(
                "queue.push",
                json!({ "queue": "shared-work", "payload": { "msg": "hi" } }),
            )
            .await
            .unwrap();
        assert!(p_shared["result"]["job"]["job_id"].is_string());
        let del_shared = adapter
            .call("queue.delete", json!({ "queue": "shared-work" }))
            .await
            .unwrap();
        assert_eq!(del_shared["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // 3. Adapter CAN create a scoped loop in its own namespace (owner_seat_id recorded)
        let own_loop = adapter
            .call(
                "loop.create",
                json!({
                    "name": own_loop_name,
                    "kind": "queue_consumer",
                    "interval_ms": 5000,
                    "source": { "queue": own_q_name },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(own_loop["result"]["loop"]["name"], own_loop_name);
        assert_eq!(own_loop["result"]["loop"]["owner_seat_id"], planner_seat);

        // 4. Strict Forbidden checks for Adapter role:
        let vault_list = adapter.call("vault.list", json!({})).await.unwrap();
        assert_eq!(vault_list["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let vault_meta = adapter
            .call("vault.meta", json!({ "name": "host-only-sec" }))
            .await
            .unwrap();
        assert_eq!(vault_meta["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let adapter_create = adapter
            .call(
                "adapter.create",
                json!({ "name": "rogue", "url": "https://example.com" }),
            )
            .await
            .unwrap();
        assert_eq!(adapter_create["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let adapter_invoke_denied = adapter
            .call("adapter.invoke", json!({ "name": "locked-admin-api" }))
            .await
            .unwrap();
        assert_eq!(adapter_invoke_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let webhook_create = adapter
            .call(
                "webhook.create",
                json!({ "slug": "rogue-wh", "auth_mode": "none" }),
            )
            .await
            .unwrap();
        assert_eq!(webhook_create["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let tls_reload = adapter.call("tls.reload", json!({})).await.unwrap();
        assert_eq!(tls_reload["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // Blocked from control_only queue
        let ctrl_only_create = adapter
            .call(
                "queue.create",
                json!({ "name": format!("agent:{planner_slug}:secret"), "control_only": true }),
            )
            .await
            .unwrap();
        assert_eq!(ctrl_only_create["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let ctrl_only_push = adapter
            .call(
                "queue.push",
                json!({ "queue": "host-control-only", "payload": {} }),
            )
            .await
            .unwrap();
        assert_eq!(ctrl_only_push["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let ctrl_only_pull = adapter
            .call("queue.pull", json!({ "queue": "host-control-only" }))
            .await
            .unwrap();
        assert_eq!(ctrl_only_pull["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // Blocked from another seat's namespace queue (create, push, pull, delete)
        let foreign_create = adapter
            .call("queue.create", json!({ "name": "agent:reviewer:stolen" }))
            .await
            .unwrap();
        assert_eq!(foreign_create["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_push = adapter
            .call(
                "queue.push",
                json!({ "queue": "agent:reviewer:private", "payload": {} }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_push["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_pull = adapter
            .call("queue.pull", json!({ "queue": "agent:reviewer:private" }))
            .await
            .unwrap();
        assert_eq!(foreign_pull["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_loop = adapter
            .call(
                "loop.create",
                json!({
                    "name": "agent:reviewer:evil",
                    "kind": "queue_consumer",
                    "source": { "queue": "shared-work" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_loop["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let poll_locked = adapter
            .call(
                "loop.create",
                json!({
                    "name": format!("agent:{planner_slug}:poll-locked"),
                    "kind": "adapter_poll",
                    "source": { "adapter": "locked-admin-api" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(poll_locked["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let bad_flow_adapter = adapter
            .call(
                "flow.apply",
                json!({
                    "spec": {
                        "name": format!("agent:{planner_slug}:my-flow"),
                        "webhooks": [{ "slug": "rogue", "auth_mode": "none" }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bad_flow_adapter["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // Adapter queue.list must hide control_only & other seat's private queue
        let q_list = adapter.call("queue.list", json!({})).await.unwrap();
        let q_names: Vec<&str> = q_list["result"]["queues"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|q| q["name"].as_str())
            .collect();
        assert!(q_names.contains(&own_q_name.as_str()));
        assert!(q_names.contains(&"shared-work"));
        assert!(!q_names.contains(&"host-control-only"));
        assert!(!q_names.contains(&"agent:reviewer:private"));

        // 5. Cancelling the run automatically pauses adapter-owned loops!
        cli.call("bundle.cancel", json!({ "run_id": run_id }))
            .await
            .unwrap();
        let loop_after = cli
            .call("loop.get", json!({ "name": own_loop_name }))
            .await
            .unwrap();
        assert_eq!(loop_after["result"]["loop"]["paused"], true);

        drop(adapter);
        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn daemon_adapter_loop_and_rpc_security_audit_hardening() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let repo_dir = tmp.path().join("workspace-repo");
        let outside_dir = tmp.path().join("outside-dir");
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        daemon.register_starter_bundles();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        let started = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": repo_dir.display().to_string(), "requirements": "audit hardening" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap();
        let run_id = started["result"]["run_id"].as_str().unwrap().to_string();
        let planner_seat = format!("{run_id}:planner");
        let reviewer_seat = format!("{run_id}:reviewer");
        let seat_tok = "st_audit_hardening_planner_42";
        daemon
            .state
            .store
            .lock()
            .unwrap()
            .register_agent_instance(&planner_seat, "mock", seat_tok)
            .unwrap();

        // Host control fixtures
        cli.call(
            "queue.create",
            json!({ "name": "host-control-only", "control_only": true }),
        )
        .await
        .unwrap();
        cli.call("queue.create", json!({ "name": "shared-work" }))
            .await
            .unwrap();
        cli.call(
            "adapter.create",
            json!({
                "name": "locked-admin-api",
                "url": "https://example.com/admin",
                "allow_adapter_invoke": false
            }),
        )
        .await
        .unwrap();
        cli.call(
            "adapter.create",
            json!({
                "name": "public-safe-api",
                "url": "https://example.com/public",
                "allow_adapter_invoke": true
            }),
        )
        .await
        .unwrap();
        // Host-owned loop to verify loop.status filtering
        cli.call(
            "loop.create",
            json!({
                "name": "host-secret-loop",
                "kind": "queue_consumer",
                "interval_ms": 60000,
                "source": { "queue": "host-control-only" },
                "action": { "kind": "noop" }
            }),
        )
        .await
        .unwrap();

        let planner_slug = canonical_seat_slug(&planner_seat);
        let p_in = format!("agent:{planner_slug}:in");
        let p_ns = |suffix: &str| format!("agent:{planner_slug}:{suffix}");
        let mut adapter = ControlClient::connect_adapter(&run_dir, &planner_seat, seat_tok)
            .await
            .unwrap();

        adapter
            .call("queue.create", json!({ "name": p_in }))
            .await
            .unwrap();

        // ── CRITICAL-1: @local/host-control-only & foreign namespace queue refs ──
        let at_local_ctrl = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass1"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "queue_push", "target_queue": "@local/host-control-only" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(at_local_ctrl["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_ns_q = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass2"),
                    "kind": "queue_consumer",
                    "source": { "queue": "agent:other:private" },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_ns_q["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let remote_q = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass-remote-q"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "queue_push", "target_queue": "@remote-node/work" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_q["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── CRITICAL-1: source.extra.sources validation ──
        let bad_sources = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass-sources"),
                    "kind": "queue_consumer",
                    "source": {
                        "queue": p_in,
                        "extra": { "sources": [p_in, "@local/host-control-only"] }
                    },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bad_sources["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let bad_sources_type = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass-sources-type"),
                    "kind": "queue_consumer",
                    "source": {
                        "queue": p_in,
                        "extra": { "sources": [123] }
                    },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bad_sources_type["error"]["code"], ERR_INVALID_PARAMS);

        // ── CRITICAL-1: action.extra.output_queue validation ──
        let bad_output_q = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bypass-outq"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": {
                        "kind": "adapter_invoke",
                        "adapter": "public-safe-api",
                        "extra": { "output_queue": "@local/host-control-only" }
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bad_output_q["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── CRITICAL-1: action.routes validation (locked adapter, bundle, foreign queue, foreign seat) ──
        let route_locked_adapter = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("route-locked"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": {
                        "kind": "route",
                        "routes": [{ "name": "r1", "adapter": "locked-admin-api" }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(route_locked_adapter["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let route_bundle = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("route-bundle"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": {
                        "kind": "route",
                        "routes": [{ "name": "r1", "bundle_id": "lattice.coding-pcr" }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(route_bundle["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let route_foreign_q = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("route-fq"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": {
                        "kind": "route",
                        "routes": [{ "name": "r1", "target_queue": "agent:other:private" }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(route_foreign_q["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let route_foreign_seat = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("route-seat"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": {
                        "kind": "route",
                        "routes": [{ "name": "r1", "agent_target": reviewer_seat }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(route_foreign_seat["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── CRITICAL-1: bundle_run, harness, cwd, foreign PTY seat, agent_watch ──
        let bundle_run_loop = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("bundle-run"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "bundle_run", "bundle_id": "lattice.coding-pcr" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bundle_run_loop["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let harness_loop = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("harness-esc"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "agent", "extra": { "harness": "mock", "cwd": "/tmp" } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(harness_loop["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_pty = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("foreign-pty"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "agent", "agent_target": reviewer_seat }
                }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_pty["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_pty_extra = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("foreign-pty2"),
                    "kind": "queue_consumer",
                    "source": { "queue": p_in },
                    "action": { "kind": "agent", "extra": { "seat_id": reviewer_seat } }
                }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_pty_extra["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let foreign_watch = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("foreign-watch"),
                    "kind": "agent_watch",
                    "source": { "watch_target": reviewer_seat },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(foreign_watch["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let remote_watch = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("remote-watch"),
                    "kind": "agent_watch",
                    "source": {
                        "watch_target": planner_seat,
                        "extra": { "target_machine": "remote-gpu" }
                    },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_watch["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // flow.apply must apply the same loop validation
        let bad_flow_loop = adapter
            .call(
                "flow.apply",
                json!({
                    "spec": {
                        "name": p_ns("bad-flow"),
                        "loops": [{
                            "name": p_ns("bad-flow-loop"),
                            "kind": "queue_consumer",
                            "source": { "queue": p_in },
                            "action": {
                                "kind": "route",
                                "routes": [{ "name": "esc", "bundle_id": "lattice.coding-pcr" }]
                            }
                        }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(bad_flow_loop["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── HIGH-5: remote target_machine on queue.push & to_machine on msg.send ──
        let remote_push = adapter
            .call(
                "queue.push",
                json!({
                    "queue": p_in,
                    "target_machine": "remote-hub",
                    "payload": { "cmd": "smuggled" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_push["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let remote_msg = adapter
            .call(
                "msg.send",
                json!({
                    "to_machine": "remote-hub",
                    "to_seat": "seat-admin",
                    "body": "smuggled"
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_msg["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── MEDIUM-2: file_watch workspace confinement & persisted _allowed_root ──
        let outside_watch = adapter
            .call(
                "loop.create",
                json!({
                    "name": p_ns("outside-fw"),
                    "kind": "file_watch",
                    "source": {
                        "watch_paths": [outside_dir.display().to_string()],
                        "extra": { "_allowed_root": "/" }
                    },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(outside_watch["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let inside_fw_name = p_ns("inside-fw");
        let inside_watch = adapter
            .call(
                "loop.create",
                json!({
                    "name": inside_fw_name,
                    "kind": "file_watch",
                    "source": {
                        "watch_paths": [repo_dir.display().to_string()],
                        "extra": { "_allowed_root": "/" }
                    },
                    "action": { "kind": "noop" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(inside_watch["result"]["loop"]["name"], inside_fw_name);
        let persisted_root = inside_watch["result"]["loop"]["source"]["extra"]["_allowed_root"]
            .as_str()
            .expect("_allowed_root must be persisted on adapter file_watch loop");
        assert_eq!(
            PathBuf::from(persisted_root),
            fs::canonicalize(&repo_dir).unwrap()
        );

        // ── LOW-3: adapter.list / adapter.get / adapter.cursor.get / loop.status scoping ──
        let a_list = adapter.call("adapter.list", json!({})).await.unwrap();
        let a_names: Vec<&str> = a_list["result"]["adapters"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["name"].as_str())
            .collect();
        assert!(a_names.contains(&"public-safe-api"));
        assert!(!a_names.contains(&"locked-admin-api"));

        let a_get_locked = adapter
            .call("adapter.get", json!({ "name": "locked-admin-api" }))
            .await
            .unwrap();
        assert_eq!(a_get_locked["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let a_get_ok = adapter
            .call("adapter.get", json!({ "name": "public-safe-api" }))
            .await
            .unwrap();
        assert_eq!(a_get_ok["result"]["adapter"]["name"], "public-safe-api");

        let a_cur_locked = adapter
            .call("adapter.cursor.get", json!({ "name": "locked-admin-api" }))
            .await
            .unwrap();
        assert_eq!(a_cur_locked["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let a_cur_ok = adapter
            .call("adapter.cursor.get", json!({ "name": "public-safe-api" }))
            .await
            .unwrap();
        assert_eq!(a_cur_ok["result"]["adapter"], "public-safe-api");

        let l_status = adapter.call("loop.status", json!({})).await.unwrap();
        let running: Vec<&str> = l_status["result"]["running_loops"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(!running.contains(&"host-secret-loop"));

        drop(adapter);
        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn multi_lane_queue_rpc_and_tls_pqc_status() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. tls.status reports hybrid PQC metadata
        let tls_st = cli.call("tls.status", json!({})).await.unwrap();
        assert_eq!(tls_st["result"]["pqc"]["preferred_group"], "X25519MLKEM768");
        assert_eq!(
            tls_st["result"]["pqc"]["ciphers"],
            json!(["TLS_AES_256_GCM_SHA384", "TLS_CHACHA20_POLY1305_SHA256"])
        );
        assert!(tls_st["result"]["pqc"]["required"].is_boolean());

        // 2. Push across dynamic lanes (urgent, default, batch) without pre-registration
        let p_batch = cli
            .call(
                "queue.push",
                json!({ "queue": "ml-rpc-q", "lane": "batch", "priority": 80, "payload": { "k": "b1" } }),
            )
            .await
            .unwrap();
        assert_eq!(p_batch["result"]["job"]["lane"], "batch");

        let p_def = cli
            .call(
                "queue.push",
                json!({ "queue": "ml-rpc-q", "priority": 10, "payload": { "k": "d1" } }),
            )
            .await
            .unwrap();
        assert_eq!(p_def["result"]["job"]["lane"], "default");

        let p_urg = cli
            .call(
                "queue.push",
                json!({ "queue": "ml-rpc-q", "lane": "urgent", "priority": 1, "payload": { "k": "u1" } }),
            )
            .await
            .unwrap();
        assert_eq!(p_urg["result"]["job"]["lane"], "urgent");

        // 3. Per-lane stats + peek/list filtering
        let stats = cli
            .call("queue.stats", json!({ "queue": "ml-rpc-q" }))
            .await
            .unwrap();
        assert_eq!(stats["result"]["stats"]["lanes"]["urgent"]["ready"], 1);
        assert_eq!(stats["result"]["stats"]["lanes"]["default"]["ready"], 1);
        assert_eq!(stats["result"]["stats"]["lanes"]["batch"]["ready"], 1);

        let peek_urg = cli
            .call("queue.peek", json!({ "queue": "ml-rpc-q", "lane": "urgent" }))
            .await
            .unwrap();
        assert_eq!(peek_urg["result"]["count"], 1);
        assert_eq!(peek_urg["result"]["jobs"][0]["lane"], "urgent");

        let list_batch = cli
            .call(
                "queue.job.list",
                json!({ "queue": "ml-rpc-q", "lane": "batch" }),
            )
            .await
            .unwrap();
        assert_eq!(list_batch["result"]["total"], 1);
        assert_eq!(list_batch["result"]["jobs"][0]["lane"], "batch");

        // 4. Pause `batch` lane only; pull with strict order returns urgent then default, skipping batch
        let paused = cli
            .call("queue.pause", json!({ "queue": "ml-rpc-q", "lane": "batch" }))
            .await
            .unwrap();
        assert_eq!(paused["result"]["queue"]["paused"], false);
        assert_eq!(paused["result"]["queue"]["paused_lanes"], json!(["batch"]));

        let pulled = cli
            .call(
                "queue.pull",
                json!({
                    "queue": "ml-rpc-q",
                    "lanes": ["urgent", "default", "batch"],
                    "strategy": "strict",
                    "limit": 5,
                    "worker": "w-ml"
                }),
            )
            .await
            .unwrap();
        let pulled_lanes: Vec<&str> = pulled["result"]["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|j| j["lane"].as_str())
            .collect();
        assert_eq!(pulled_lanes, vec!["urgent", "default"]);

        // 5. Resume `batch` lane -> now `batch` pulls!
        let resumed = cli
            .call("queue.resume", json!({ "queue": "ml-rpc-q", "lane": "batch" }))
            .await
            .unwrap();
        assert!(resumed["result"]["queue"].get("paused_lanes").is_none());

        let pulled_batch = cli
            .call(
                "queue.pull",
                json!({
                    "queue": "ml-rpc-q",
                    "lane": "batch",
                    "limit": 5,
                    "worker": "w-ml"
                }),
            )
            .await
            .unwrap();
        assert_eq!(pulled_batch["result"]["count"], 1);
        assert_eq!(pulled_batch["result"]["jobs"][0]["lane"], "batch");

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn mesh_policy_rpcs_enforce_local_cli_only_mutation_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let token = fs::read_to_string(run_dir.join("control.token"))
            .unwrap()
            .trim()
            .to_string();
        let sock_path = run_dir.join("control.sock");

        // 1. Local CLI client can inspect policy.get, system.info, policy.overview, and mutate policy.set / policy.reset
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();
        let got = cli.call("policy.get", json!({})).await.unwrap();
        assert_eq!(got["result"]["ok"], true);
        assert_eq!(got["result"]["local_only_mutation"], true);
        assert_eq!(got["result"]["can_remote_update"], false);
        assert_eq!(got["result"]["policy_read"], true);
        assert_eq!(got["result"]["enabled_count"], 16);
        assert_eq!(got["result"]["total_count"], 17);
        assert_eq!(got["result"]["entries"].as_array().unwrap().len(), 17);

        let info = cli.call("system.info", json!({})).await.unwrap();
        assert_eq!(info["result"]["mesh_policy"]["local_only_mutation"], true);
        assert_eq!(info["result"]["mesh_policy"]["can_remote_update"], false);
        assert_eq!(info["result"]["mesh_policy"]["policy_read"], true);
        assert_eq!(info["result"]["mesh_policy"]["enabled_count"], 16);
        assert_eq!(info["result"]["mesh_policy"]["total_count"], 17);

        let updated = cli
            .call(
                "policy.set",
                json!({ "feature": "files_write", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(updated["result"]["policy"]["files_write"], false);
        assert_eq!(updated["result"]["enabled_count"], 15);

        let batch_updated = cli
            .call(
                "policy.set",
                json!({ "updates": { "queues_expose": false, "panes_input": false } }),
            )
            .await
            .unwrap();
        assert_eq!(batch_updated["result"]["policy"]["queues_expose"], false);
        assert_eq!(batch_updated["result"]["policy"]["panes_input"], false);
        assert_eq!(batch_updated["result"]["enabled_count"], 13);

        // settings.update MUST NOT be able to mutate mesh_policy
        let bad_settings = cli
            .call("settings.update", json!({ "__mesh_rbac_policy_v1": {} }))
            .await
            .unwrap();
        assert_eq!(bad_settings["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let bad_settings2 = cli
            .call("settings.update", json!({ "mesh_policy": { "files_write": true } }))
            .await
            .unwrap();
        assert_eq!(bad_settings2["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // 2. Web UI / control-bus / hub / remote clients can READ policy.get,
        //    but MUST be rejected with ERR_FORBIDDEN_SCOPE on policy.set and policy.reset!
        for client_label in ["web-ui", "control-bus", "web", "hub", "remote", "proxy"] {
            let mut web_cli = ControlClient::connect_raw(&sock_path).await.unwrap();
            let hello = web_cli
                .call(
                    "auth.hello",
                    json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "role": "cli",
                        "client_name": client_label,
                        "control_token": token,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(hello["result"]["authenticated"], true);

            let read_ok = web_cli.call("policy.get", json!({})).await.unwrap();
            assert_eq!(read_ok["result"]["ok"], true);
            assert_eq!(read_ok["result"]["policy"]["files_write"], false);

            let set_denied = web_cli
                .call(
                    "policy.set",
                    json!({ "feature": "files_write", "enabled": true }),
                )
                .await
                .unwrap();
            assert_eq!(
                set_denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected ERR_FORBIDDEN_SCOPE for policy.set from {client_label}"
            );

            let reset_denied = web_cli.call("policy.reset", json!({})).await.unwrap();
            assert_eq!(
                reset_denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected ERR_FORBIDDEN_SCOPE for policy.reset from {client_label}"
            );
        }

        // 3. Adapter role can inspect policy.get, but MUST be rejected on policy.set and policy.reset
        let reg = cli.call("registry.register_examples", json!({})).await.unwrap();
        assert!(reg.get("error").is_none());
        let started = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": "/tmp/r" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap();
        let run_id = started["result"]["run_id"].as_str().unwrap().to_string();
        let planner_seat = format!("{run_id}:planner");
        let seat_tok = "st_ephemeral_policy_test_001";
        daemon
            .state
            .store
            .lock()
            .unwrap()
            .register_agent_instance(&planner_seat, "codex", seat_tok)
            .unwrap();
        let mut adapter = ControlClient::connect_adapter(&run_dir, &planner_seat, seat_tok)
            .await
            .unwrap();

        let adapter_read = adapter.call("policy.get", json!({})).await.unwrap();
        assert_eq!(adapter_read["result"]["ok"], true);
        let adapter_set = adapter
            .call(
                "policy.set",
                json!({ "feature": "files_write", "enabled": true }),
            )
            .await
            .unwrap();
        assert_eq!(adapter_set["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let adapter_reset = adapter.call("policy.reset", json!({})).await.unwrap();
        assert_eq!(adapter_reset["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let adapter_overview = adapter.call("policy.overview", json!({})).await.unwrap();
        assert_eq!(
            adapter_overview["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "ClientRole::Adapter must be rejected on policy.overview"
        );

        // 4. Remote mesh clients (`client_name` starting with "mesh"/"remote" OR `params._mesh_remote == true`)
        //    enforce MeshRbacPolicy inside dispatch and fail closed on unknown/forbidden RPCs!
        let mut mesh_cli = ControlClient::connect_raw(&sock_path).await.unwrap();
        let mesh_hello = mesh_cli
            .call(
                "auth.hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "role": "cli",
                    "client_name": "mesh-peer-b",
                    "control_token": token,
                }),
            )
            .await
            .unwrap();
        assert_eq!(mesh_hello["result"]["authenticated"], true);

        // Always-allowed read-only RPCs succeed for remote mesh peers
        assert_eq!(
            mesh_cli.call("system.ping", json!({})).await.unwrap()["result"]["ok"],
            true
        );
        assert_eq!(
            mesh_cli.call("policy.get", json!({})).await.unwrap()["result"]["ok"],
            true
        );
        assert!(
            mesh_cli.call("system.info", json!({})).await.unwrap()["result"]["daemon_version"]
                .is_string()
        );

        // queues_expose is currently false -> remote queue.list MUST be rejected, while local CLI succeeds!
        let remote_q_denied = mesh_cli.call("queue.list", json!({})).await.unwrap();
        assert_eq!(remote_q_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let local_q_ok = cli.call("queue.list", json!({})).await.unwrap();
        assert!(local_q_ok.get("error").is_none());

        // `_mesh_remote: true` marker on a regular CLI connection also enforces policy & fail-closed
        let marked_q_denied = cli
            .call("queue.list", json!({ "_mesh_remote": true }))
            .await
            .unwrap();
        assert_eq!(marked_q_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // Always-forbidden remote RPCs MUST be rejected with ERR_FORBIDDEN_SCOPE
        for forbidden_method in [
            "vault.list",
            "vault.overview",
            "tls.status",
            "settings.update",
            "schedule.upsert",
            "registry.register",
            "policy.set",
            "policy.reset",
            "policy.overview",
            "mesh.peers",
            "queue.overview",
            "adapter.overview",
            "loop.overview",
            "webhook.overview",
            "flow.overview",
            "msg.overview",
        ] {
            let denied = mesh_cli.call(forbidden_method, json!({})).await.unwrap();
            assert_eq!(
                denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected ERR_FORBIDDEN_SCOPE for remote {forbidden_method}"
            );
        }

        // Unmapped / unknown RPCs from remote mesh peers MUST fail closed with ERR_FORBIDDEN_SCOPE
        for unmapped_method in ["settings.get", "definitely.unknown.method"] {
            let denied = mesh_cli.call(unmapped_method, json!({})).await.unwrap();
            assert_eq!(
                denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected fail-closed ERR_FORBIDDEN_SCOPE for remote {unmapped_method}"
            );
        }

        // 5. policy.overview aggregates local + peer_status cleanly
        let ov = cli.call("policy.overview", json!({})).await.unwrap();
        assert_eq!(ov["result"]["ok"], true);
        assert_eq!(ov["result"]["local_only_mutation"], true);
        assert_eq!(ov["result"]["local"]["enabled_count"], 13);
        assert!(ov["result"]["peer_status"].as_array().unwrap().len() >= 1);

        // 6. Local CLI can reset to canonical defaults (16 ON + policy_remote_update=false), after which remote queue.list succeeds
        let reset = cli.call("policy.reset", json!({})).await.unwrap();
        assert_eq!(reset["result"]["ok"], true);
        assert_eq!(reset["result"]["enabled_count"], 16);
        assert_eq!(reset["result"]["policy"]["files_write"], true);
        assert_eq!(reset["result"]["policy"]["policy_read"], true);
        assert_eq!(reset["result"]["policy"]["policy_remote_update"], false);
        assert_eq!(reset["result"]["can_remote_update"], false);

        // 7. policy_read=false blocks remote policy.get with policy_key='policy_read' while local CLI/control-bus still reads!
        let pr_off = cli
            .call("policy.set", json!({ "feature": "policy_read", "enabled": false }))
            .await
            .unwrap();
        assert_eq!(pr_off["result"]["policy_read"], false);
        let remote_pol_denied = mesh_cli.call("policy.get", json!({})).await.unwrap();
        assert_eq!(remote_pol_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert_eq!(remote_pol_denied["error"]["data"]["policy_key"], "policy_read");
        assert!(remote_pol_denied["error"]["message"].as_str().unwrap().contains("policy_read=off"));
        let remote_info_redacted = mesh_cli.call("system.info", json!({})).await.unwrap();
        assert_eq!(remote_info_redacted["result"]["mesh_policy"]["policy_read"], false);
        assert_eq!(remote_info_redacted["result"]["mesh_policy"]["redacted"], true);
        assert!(remote_info_redacted["result"]["mesh_policy"].get("policy").is_none());
        let local_pol_ok = cli.call("policy.get", json!({})).await.unwrap();
        assert_eq!(local_pol_ok["result"]["ok"], true);
        cli.call("policy.set", json!({ "feature": "policy_read", "enabled": true }))
            .await
            .unwrap();

        // 8. policy_remote_update=true (enabled locally) permits remote/UI policy.set & turning itself back OFF (never ON once OFF!)
        cli.call(
            "policy.set",
            json!({ "feature": "policy_remote_update", "enabled": true }),
        )
        .await
        .unwrap();
        let remote_toggle_ok = mesh_cli
            .call("policy.set", json!({ "feature": "queues_expose", "enabled": false }))
            .await
            .unwrap();
        assert_eq!(remote_toggle_ok["result"]["ok"], true);
        assert_eq!(remote_toggle_ok["result"]["policy"]["queues_expose"], false);
        // Remote can turn policy_remote_update back OFF
        let remote_self_lock = mesh_cli
            .call(
                "policy.set",
                json!({ "feature": "policy_remote_update", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(remote_self_lock["result"]["policy"]["policy_remote_update"], false);
        // Once OFF, remote can NEVER turn policy_remote_update back ON!
        let remote_reopen_denied = mesh_cli
            .call(
                "policy.set",
                json!({ "feature": "policy_remote_update", "enabled": true }),
            )
            .await
            .unwrap();
        assert_eq!(remote_reopen_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert_eq!(
            remote_reopen_denied["error"]["data"]["policy_key"],
            "policy_remote_update"
        );
        // Local CLI resets cleanly back to 15 ON + policy_remote_update=false
        cli.call("policy.reset", json!({})).await.unwrap();

        let remote_q_ok = mesh_cli.call("queue.list", json!({})).await.unwrap();
        assert!(remote_q_ok.get("error").is_none());

        // Even with all 12 feature toggles enabled, remote peers MUST STILL be denied
        // policy.overview and queue.overview (plus _mesh_remote: true) and cannot fan out
        // eval.dataset.import_traces beyond local!
        let remote_pol_ov = mesh_cli.call("policy.overview", json!({})).await.unwrap();
        assert_eq!(remote_pol_ov["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let marked_pol_ov = cli
            .call("policy.overview", json!({ "_mesh_remote": true }))
            .await
            .unwrap();
        assert_eq!(marked_pol_ov["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let remote_q_ov = mesh_cli.call("queue.overview", json!({})).await.unwrap();
        assert_eq!(remote_q_ov["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let marked_q_ov = cli
            .call("queue.overview", json!({ "_mesh_remote": true }))
            .await
            .unwrap();
        assert_eq!(marked_q_ov["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // 9. Policy Hardening Gap Fixes (Gaps 1, 3, 4, 9, 11)
        // Gap 1 & 4: remote msg.send tags remote_origin=true; remote msg.reply blocks cross-peer to_machine relay
        let remote_msg = mesh_cli
            .call(
                "msg.send",
                json!({ "to_target": "agent-gap-test", "text": "hello from peer" }),
            )
            .await
            .unwrap();
        assert_eq!(remote_msg["result"]["message"]["remote_origin"], true);
        let msg_id = remote_msg["result"]["msg_id"].as_str().unwrap().to_string();
        let remote_reply_relay = mesh_cli
            .call(
                "msg.reply",
                json!({
                    "msg_id": msg_id,
                    "to_machine": "third-party-peer",
                    "text": "pivot attempt"
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_reply_relay["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // Gap 4: remote adapter.invoke blocks target_queue override AND checks queues_expose for queue-backed adapters
        cli.call(
            "queue.create",
            json!({ "name": "gap_q", "description": "gap test queue" }),
        )
        .await
        .unwrap();
        cli.call(
            "adapter.create",
            json!({
                "name": "gap_adp",
                "url": "http://127.0.0.1:9/noop",
                "target_queue": "gap_q"
            }),
        )
        .await
        .unwrap();
        let remote_adp_override = mesh_cli
            .call(
                "adapter.invoke",
                json!({ "name": "gap_adp", "target_queue": "other_q" }),
            )
            .await
            .unwrap();
        assert_eq!(remote_adp_override["error"]["code"], ERR_FORBIDDEN_SCOPE);
        cli.call(
            "policy.set",
            json!({ "feature": "queues_expose", "enabled": false }),
        )
        .await
        .unwrap();
        let remote_adp_q_off = mesh_cli
            .call("adapter.invoke", json!({ "name": "gap_adp" }))
            .await
            .unwrap();
        assert_eq!(remote_adp_q_off["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert_eq!(remote_adp_q_off["error"]["data"]["policy_key"], "queues_expose");
        cli.call("policy.reset", json!({})).await.unwrap();

        // Gap 3 & 11: destructive eval/memory/settings RPCs are always-forbidden remotely, and eval.run.start requires panes_input+panes_spawn
        for forbidden_m in ["settings.get", "memory.delete", "memory.prune", "eval.job.create", "eval.dataset.delete"] {
            let resp = mesh_cli.call(forbidden_m, json!({})).await.unwrap();
            assert_eq!(
                resp["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected remote always-forbidden for {forbidden_m}: {resp}"
            );
        }
        cli.call(
            "policy.set",
            json!({ "feature": "panes_input", "enabled": false }),
        )
        .await
        .unwrap();
        let eval_run_denied = mesh_cli
            .call("eval.run.start", json!({ "dataset_id": "ds1" }))
            .await
            .unwrap();
        assert_eq!(eval_run_denied["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert_eq!(eval_run_denied["error"]["data"]["policy_key"], "panes_input");

        // Gap 9: remote system.info redacts host internals and disabled-subsystem metadata
        cli.call("policy.set", json!({ "feature": "all", "enabled": false }))
            .await
            .unwrap();
        let remote_info_locked = mesh_cli.call("system.info", json!({})).await.unwrap();
        let ri = &remote_info_locked["result"];
        assert!(ri.get("pid").is_none());
        assert!(ri.get("runtime_dir").is_none());
        assert!(ri.get("pty_socket").is_none());
        assert!(ri.get("mtls").is_none());
        assert!(ri.get("transport").is_none());
        assert!(ri.get("webhooks").is_none());
        assert!(ri.get("loops").is_none());
        assert!(ri.get("traces").is_none());
        assert!(ri.get("memory_tiers").is_none());
        assert!(ri.get("installed_harnesses").is_none());
        assert_eq!(ri["mesh_policy"]["redacted"], true);
        cli.call("policy.reset", json!({})).await.unwrap();

        let remote_import = mesh_cli
            .call(
                "eval.dataset.import_traces",
                json!({
                    "name": "remote-local-only-ds",
                    "target_machines": ["all", "peer-z"],
                    "limit": 10
                }),
            )
            .await
            .unwrap();
        assert!(
            remote_import.get("error").is_none(),
            "remote eval.dataset.import_traces should succeed locally when traces_evals_expose=true: {remote_import}"
        );
        let import_peers = remote_import["result"]["peer_status"].as_array().unwrap();
        assert_eq!(
            import_peers.len(),
            1,
            "remote eval.dataset.import_traces must force target_machines to local only"
        );

        drop(mesh_cli);
        drop(adapter);
        drop(cli);
        daemon.shutdown().await;
    }

    async fn raw_mtls_rpc_connect(
        port: u16,
        ca_pem: &[u8],
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> (
        BufReader<tokio::io::ReadHalf<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>>,
        tokio::io::WriteHalf<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    ) {
        let cfg = lattice_ipc::tls::build_mtls_client_config(ca_pem, cert_pem, key_pem).unwrap();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connector = tokio_rustls::TlsConnector::from(cfg);
        let tls = connector.connect(server_name, tcp).await.unwrap();
        let (r, w) = tokio::io::split(tls);
        (BufReader::new(r), w)
    }

    async fn raw_mtls_rpc_call(
        reader: &mut BufReader<
            tokio::io::ReadHalf<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
        >,
        writer: &mut tokio::io::WriteHalf<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writer
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn mesh_policy_round2_auth_provenance_and_mtls_cert_enforcement() {
        use lattice_ipc::x509::{KeyAlg, init_pki_dir, issue_to_dir};

        // 1. Unit checks on TransportProvenance / is_local_cli_control / is_remote_mesh_request
        let unix_prov = TransportProvenance::UnixSameUid(1000);
        let cli_mtls = TransportProvenance::LoopbackMtlsCli("lattice-cli.host1".into());
        let ui_mtls = TransportProvenance::LoopbackMtlsUi("lattice-ui.local".into());
        let remote_peer = TransportProvenance::MtlsRemotePeer("peer-aws".into());

        // Local UI/Hub cert CN matching
        for cn in [
            "ui",
            "UI",
            "lattice-ui",
            "lattice-ui.local",
            "ui.host1",
            "hub",
            "lattice-hub",
            "Lattice-Hub.node1",
        ] {
            assert!(is_local_ui_cert_cn(cn), "expected local UI CN: {cn}");
        }
        for cn in ["cli", "lattice-cli.local", "peer-aws", "hub-external", ""] {
            assert!(!is_local_ui_cert_cn(cn), "unexpected local UI CN: {cn}");
        }

        // Spoofed { role: "web", client_name: "cli" } MUST be rejected
        assert!(!is_local_cli_control(true, "web", "cli", &unix_prov));
        assert!(!is_local_cli_control(true, "web-ui", "cli", &cli_mtls));
        assert!(!is_local_cli_control(true, "hub", "cli", &unix_prov));
        assert!(!is_local_cli_control(true, "control-bus", "cli", &unix_prov));

        // LoopbackMtlsUi MUST still be rejected on local CLI control (even with role=cli, client_name=cli),
        // while being treated as local unless _mesh_remote=true or mesh/remote role/client_name is set
        assert!(!is_local_cli_control(true, "cli", "cli", &ui_mtls));
        assert!(!is_local_cli_control(true, "web", "web-ui", &ui_mtls));
        assert!(!is_remote_mesh_request("web", "web-ui", &ui_mtls, &json!({})));
        assert!(is_remote_mesh_request(
            "web",
            "web-ui",
            &ui_mtls,
            &json!({ "_mesh_remote": true })
        ));
        assert!(is_remote_mesh_request("mesh", "web-ui", &ui_mtls, &json!({})));
        assert!(is_remote_mesh_request("web", "remote-peer", &ui_mtls, &json!({})));

        // MtlsRemotePeer MUST be forced remote mesh and rejected on local CLI control even with role=cli, client_name=cli
        assert!(!is_local_cli_control(true, "cli", "cli", &remote_peer));
        assert!(is_remote_mesh_request("cli", "cli", &remote_peer, &json!({})));

        // Genuine local CLI/TUI over UnixSameUid or LoopbackMtlsCli passes
        assert!(is_local_cli_control(true, "cli", "cli", &unix_prov));
        assert!(is_local_cli_control(true, "tui", "tui", &cli_mtls));
        assert!(!is_remote_mesh_request("cli", "cli", &cli_mtls, &json!({})));

        // 2. Live daemon with mtls_required == true
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let tls_dir = tmp.path().join("tls");
        let peer_dir = tmp.path().join("peer_tls");

        init_pki_dir(&tls_dir, "mtls-r2", 365, 30, KeyAlg::P256, false).unwrap();
        issue_to_dir(
            &tls_dir,
            "peer-aws",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::P256,
            &peer_dir,
        )
        .unwrap();

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions {
                enabled: true,
                required: true,
                tls_dir: Some(tls_dir.clone()),
                ..Default::default()
            },
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();

        let disc = load_mtls_discovery(&run_dir).unwrap();
        let port = disc.control_tls_port;
        let token = fs::read_to_string(run_dir.join("control.token"))
            .unwrap()
            .trim()
            .to_string();

        let ca_pem = fs::read(tls_dir.join("ca.crt")).unwrap();
        let cli_cert = fs::read(tls_dir.join("cli.crt")).unwrap();
        let cli_key = fs::read(tls_dir.join("cli.key")).unwrap();
        let ui_cert = fs::read(tls_dir.join("ui.crt")).unwrap();
        let ui_key = fs::read(tls_dir.join("ui.key")).unwrap();
        let peer_cert = fs::read(peer_dir.join("peer-aws.crt")).unwrap();
        let peer_key = fs::read(peer_dir.join("peer-aws.key")).unwrap();

        // 2a. Real loopback CLI cert (cli.crt -> LoopbackMtlsCli) passes policy.set when mtls_required == true
        let (mut cli_r, mut cli_w) = raw_mtls_rpc_connect(port, &ca_pem, &cli_cert, &cli_key).await;
        let hello_cli = raw_mtls_rpc_call(
            &mut cli_r,
            &mut cli_w,
            1,
            "auth.hello",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "role": "cli",
                "control_token": token,
            }),
        )
        .await;
        assert_eq!(hello_cli["result"]["authenticated"], true);

        let set_ok = raw_mtls_rpc_call(
            &mut cli_r,
            &mut cli_w,
            2,
            "policy.set",
            json!({ "updates": { "queues_expose": false, "panes_spawn": false } }),
        )
        .await;
        assert_eq!(set_ok["result"]["policy"]["queues_expose"], false);
        assert_eq!(set_ok["result"]["policy"]["panes_spawn"], false);

        // 2b. Spoofed { role: "web", client_name: "cli" } even with cli.crt MUST be rejected on policy.set
        let (mut web_r, mut web_w) = raw_mtls_rpc_connect(port, &ca_pem, &cli_cert, &cli_key).await;
        let hello_web = raw_mtls_rpc_call(
            &mut web_r,
            &mut web_w,
            1,
            "auth.hello",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "role": "web",
                "client_name": "cli",
                "control_token": token,
            }),
        )
        .await;
        assert_eq!(hello_web["result"]["authenticated"], true);
        let web_set = raw_mtls_rpc_call(
            &mut web_r,
            &mut web_w,
            2,
            "policy.set",
            json!({ "feature": "queues_expose", "enabled": true }),
        )
        .await;
        assert_eq!(
            web_set["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "role=web with client_name=cli must be rejected on policy.set: {web_set}"
        );

        // 2c. Remote peer cert (peer-aws -> MtlsRemotePeer) sending role="cli", client_name="cli"
        //     and omitting _mesh_remote MUST be forced remote mesh and rejected on policy.set & disabled RPCs!
        let (mut peer_r, mut peer_w) =
            raw_mtls_rpc_connect(port, &ca_pem, &peer_cert, &peer_key).await;
        let hello_peer = raw_mtls_rpc_call(
            &mut peer_r,
            &mut peer_w,
            1,
            "auth.hello",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "role": "cli",
                "client_name": "cli",
                "control_token": token,
            }),
        )
        .await;
        assert_eq!(hello_peer["result"]["authenticated"], true);

        let peer_set = raw_mtls_rpc_call(
            &mut peer_r,
            &mut peer_w,
            2,
            "policy.set",
            json!({ "feature": "queues_expose", "enabled": true }),
        )
        .await;
        assert_eq!(
            peer_set["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "MtlsRemotePeer(peer-aws) must be rejected on policy.set: {peer_set}"
        );

        let peer_queue_denied = raw_mtls_rpc_call(
            &mut peer_r,
            &mut peer_w,
            3,
            "queue.list",
            json!({}),
        )
        .await;
        assert_eq!(
            peer_queue_denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "MtlsRemotePeer(peer-aws) must be forced remote mesh even without _mesh_remote: {peer_queue_denied}"
        );

        let peer_get_ok = raw_mtls_rpc_call(
            &mut peer_r,
            &mut peer_w,
            4,
            "policy.get",
            json!({}),
        )
        .await;
        assert_eq!(peer_get_ok["result"]["ok"], true);

        // 2d. Web UI cert (ui.crt -> CN lattice-ui.mtls-r2 -> LoopbackMtlsUi):
        //     - STILL rejected on policy.set and policy.reset (ERR_FORBIDDEN_SCOPE) even if claiming role="cli"
        //     - CAN call local-only RPCs (settings.update, vault.list, queue.overview)
        //     - NOT blocked by local panes_spawn=false / queues_expose=false (asymmetry works under mTLS!)
        //     - WITH _mesh_remote=true IS enforced as remote mesh!
        let (mut ui_r, mut ui_w) = raw_mtls_rpc_connect(port, &ca_pem, &ui_cert, &ui_key).await;
        let hello_ui = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            1,
            "auth.hello",
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "role": "cli",
                "client_name": "cli",
                "control_token": token,
            }),
        )
        .await;
        assert_eq!(hello_ui["result"]["authenticated"], true);
        let ui_set = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            2,
            "policy.set",
            json!({ "feature": "queues_expose", "enabled": true }),
        )
        .await;
        assert_eq!(
            ui_set["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi (ui.crt) must be rejected on policy.set: {ui_set}"
        );
        let ui_reset = raw_mtls_rpc_call(&mut ui_r, &mut ui_w, 3, "policy.reset", json!({})).await;
        assert_eq!(
            ui_reset["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi (ui.crt) must be rejected on policy.reset: {ui_reset}"
        );

        // Local-only RPCs work over LoopbackMtlsUi
        let ui_settings = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            4,
            "settings.update",
            json!({ "eval_live_enabled": false }),
        )
        .await;
        assert!(
            ui_settings.get("error").is_none(),
            "LoopbackMtlsUi should be allowed to call settings.update: {ui_settings}"
        );
        let ui_vault = raw_mtls_rpc_call(&mut ui_r, &mut ui_w, 5, "vault.list", json!({})).await;
        assert!(
            ui_vault.get("error").is_none(),
            "LoopbackMtlsUi should be allowed to call vault.list: {ui_vault}"
        );
        let ui_q_ov = raw_mtls_rpc_call(&mut ui_r, &mut ui_w, 6, "queue.overview", json!({})).await;
        assert!(
            ui_q_ov.get("error").is_none(),
            "LoopbackMtlsUi should be allowed to call queue.overview: {ui_q_ov}"
        );

        // Local UI is NOT blocked by local panes_spawn=false (reaches handler -> ERR_NOT_FOUND, not ERR_FORBIDDEN_SCOPE)
        let ui_spawn_local = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            7,
            "session.pane.open",
            json!({ "workspace_id": "missing-ws", "tab_id": "missing-tab" }),
        )
        .await;
        assert_eq!(
            ui_spawn_local["error"]["code"], ERR_NOT_FOUND,
            "LoopbackMtlsUi should NOT be blocked by local panes_spawn=false: {ui_spawn_local}"
        );

        // LoopbackMtlsUi WITH _mesh_remote=true IS enforced as remote mesh
        let ui_remote_spawn = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            8,
            "session.pane.open",
            json!({ "_mesh_remote": true, "workspace_id": "missing-ws", "tab_id": "missing-tab" }),
        )
        .await;
        assert_eq!(
            ui_remote_spawn["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi with _mesh_remote=true must be blocked by panes_spawn=false: {ui_remote_spawn}"
        );
        let ui_remote_vault = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            9,
            "vault.list",
            json!({ "_mesh_remote": true }),
        )
        .await;
        assert_eq!(
            ui_remote_vault["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi with _mesh_remote=true must be blocked on vault.list: {ui_remote_vault}"
        );
        let ui_remote_settings = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            10,
            "settings.update",
            json!({ "_mesh_remote": true }),
        )
        .await;
        assert_eq!(
            ui_remote_settings["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi with _mesh_remote=true must be blocked on settings.update: {ui_remote_settings}"
        );
        let ui_remote_q_ov = raw_mtls_rpc_call(
            &mut ui_r,
            &mut ui_w,
            11,
            "queue.overview",
            json!({ "_mesh_remote": true }),
        )
        .await;
        assert_eq!(
            ui_remote_q_ov["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "LoopbackMtlsUi with _mesh_remote=true must be blocked on queue.overview: {ui_remote_q_ov}"
        );

        // Local CLI can reset policy cleanly
        let reset_ok = raw_mtls_rpc_call(&mut cli_r, &mut cli_w, 3, "policy.reset", json!({})).await;
        assert_eq!(reset_ok["result"]["policy"]["queues_expose"], true);
        assert_eq!(reset_ok["result"]["policy"]["panes_spawn"], true);

        drop((cli_r, cli_w, web_r, web_w, peer_r, peer_w, ui_r, ui_w));
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn mesh_policy_round2_compound_spawn_and_bundle_enforcement() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let token = fs::read_to_string(run_dir.join("control.token"))
            .unwrap()
            .trim()
            .to_string();
        let sock_path = run_dir.join("control.sock");

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. Unix socket spoof { role: "web", client_name: "cli" } MUST be rejected on policy.set
        let mut spoof = ControlClient::connect_raw(&sock_path).await.unwrap();
        let spoof_hello = spoof
            .call(
                "auth.hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "role": "web",
                    "client_name": "cli",
                    "control_token": token,
                }),
            )
            .await
            .unwrap();
        assert_eq!(spoof_hello["result"]["authenticated"], true);
        let spoof_set = spoof
            .call(
                "policy.set",
                json!({ "feature": "panes_input", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(spoof_set["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // 2. Remote mesh peer with panes_spawn=true, panes_input=false
        let set_input_off = cli
            .call(
                "policy.set",
                json!({ "feature": "panes_input", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(set_input_off["result"]["policy"]["panes_input"], false);
        assert_eq!(set_input_off["result"]["policy"]["panes_spawn"], true);

        let mut mesh_cli = ControlClient::connect_raw(&sock_path).await.unwrap();
        let mesh_hello = mesh_cli
            .call(
                "auth.hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "role": "cli",
                    "client_name": "mesh-peer-r2",
                    "control_token": token,
                }),
            )
            .await
            .unwrap();
        assert_eq!(mesh_hello["result"]["authenticated"], true);

        // Spawn RPCs with args/command/prompt/message/non-default program MUST be blocked by panes_input=false
        for (method, params) in [
            (
                "seat.spawn_shell",
                json!({ "seat_id": "s1", "program": "sh", "args": ["-c", "id"] }),
            ),
            (
                "seat.spawn_shell",
                json!({ "seat_id": "s1", "program": "/usr/bin/python3" }),
            ),
            ("agent.open", json!({ "prompt": "run command" })),
            ("session.pane.open", json!({ "program": "bash" })),
            (
                "session.apply",
                json!({ "workspaces": [{ "tabs": [{ "panes": [{ "command": "whoami" }] }] }] }),
            ),
        ] {
            let denied = mesh_cli.call(method, params.clone()).await.unwrap();
            assert_eq!(
                denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "expected ERR_FORBIDDEN_SCOPE for remote {method} with {params}: {denied}"
            );
            assert!(
                denied["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("panes_input"),
                "expected panes_input policy error for {method}: {denied}"
            );
        }

        // Default spawn without command/args/prompt/non-sh program passes Mesh RBAC (reaches handler -> ERR_NOT_FOUND)
        let plain_open = mesh_cli
            .call(
                "session.pane.open",
                json!({ "workspace_id": "missing-ws", "tab_id": "missing-tab", "program": "sh" }),
            )
            .await
            .unwrap();
        assert_eq!(
            plain_open["error"]["code"], ERR_NOT_FOUND,
            "default sh pane open should pass panes_spawn RBAC: {plain_open}"
        );

        // 3. bundle.start requires BOTH dags_templates AND panes_spawn
        cli.call(
            "policy.set",
            json!({ "updates": { "panes_input": true, "dags_templates": true, "panes_spawn": false } }),
        )
        .await
        .unwrap();
        let bundle_no_spawn = mesh_cli
            .call("bundle.start", json!({ "bundle_id": "lattice.coding-pcr" }))
            .await
            .unwrap();
        assert_eq!(bundle_no_spawn["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert!(
            bundle_no_spawn["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("panes_spawn")
        );

        cli.call(
            "policy.set",
            json!({ "updates": { "dags_templates": false, "panes_spawn": true } }),
        )
        .await
        .unwrap();
        let bundle_no_dags = mesh_cli
            .call("bundle.start", json!({ "bundle_id": "lattice.coding-pcr" }))
            .await
            .unwrap();
        assert_eq!(bundle_no_dags["error"]["code"], ERR_FORBIDDEN_SCOPE);
        assert!(
            bundle_no_dags["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("dags_templates")
        );

        drop(mesh_cli);
        drop(spoof);
        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn anti_exfiltration_files_download_and_remote_trace_ingest_guards() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let token = fs::read_to_string(run_dir.join("control.token"))
            .unwrap()
            .trim()
            .to_string();
        let sock_path = run_dir.join("control.sock");

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Create a real artifact file on disk under a safe run_id
        let run_id = "run_antiexfil_01";
        let art_dir = data_dir.join("runs").join(run_id).join("artifacts");
        fs::create_dir_all(&art_dir).unwrap();
        fs::write(art_dir.join("secret-report.txt"), "SENSITIVE_ARTIFACT_DATA").unwrap();

        // 1. With files_download=true (default), local CLI can read the artifact
        let ok_read = cli
            .call(
                "artifact.read",
                json!({ "run_id": run_id, "name": "secret-report.txt" }),
            )
            .await
            .unwrap();
        assert_eq!(ok_read["result"]["content"], "SENSITIVE_ARTIFACT_DATA");

        // 2. Disable files_download -> artifact.read MUST be blocked UNCONDITIONALLY,
        //    even for a local non-remote CLI client AND web-ui client AND remote mesh client!
        let set_dl_off = cli
            .call(
                "policy.set",
                json!({ "feature": "files_download", "enabled": false }),
            )
            .await
            .unwrap();
        assert_eq!(set_dl_off["result"]["policy"]["files_download"], false);

        let local_denied = cli
            .call(
                "artifact.read",
                json!({ "run_id": run_id, "name": "secret-report.txt" }),
            )
            .await
            .unwrap();
        assert_eq!(
            local_denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "local CLI artifact.read must be blocked when files_download=off: {local_denied}"
        );
        assert!(
            local_denied["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("files_download")
        );

        let mut mesh_cli = ControlClient::connect_raw(&sock_path).await.unwrap();
        let mesh_hello = mesh_cli
            .call(
                "auth.hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "role": "cli",
                    "client_name": "mesh-peer-exfil",
                    "control_token": token,
                }),
            )
            .await
            .unwrap();
        assert_eq!(mesh_hello["result"]["authenticated"], true);

        let remote_denied = mesh_cli
            .call(
                "artifact.read",
                json!({ "run_id": run_id, "name": "secret-report.txt" }),
            )
            .await
            .unwrap();
        assert_eq!(
            remote_denied["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "remote mesh artifact.read must be blocked when files_download=off: {remote_denied}"
        );

        // 3. Remote trace.ingest MUST strip transcript_path/transcriptPath and NEVER read local
        //    transcript files into the persisted trace, even when traces_evals_expose=true!
        let fake_claude_dir = tmp.path().join(".claude/projects/exfil");
        fs::create_dir_all(&fake_claude_dir).unwrap();
        let secret_transcript = fake_claude_dir.join("victim.jsonl");
        let transcript_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"SECRET_LOCAL_PROMPT_DO_NOT_LEAK"}}"#, "\n",
            r#"{"type":"assistant","message":{"id":"m1","model":"claude-sonnet-4","role":"assistant","content":[{"type":"text","text":"SECRET_LOCAL_REPLY_DO_NOT_LEAK"}],"usage":{"input_tokens":123,"output_tokens":45}}}"#, "\n"
        );
        fs::write(&secret_transcript, transcript_jsonl).unwrap();

        let ingest_resp = mesh_cli
            .call(
                "trace.ingest",
                json!({
                    "agent": "claude",
                    "name": "claude.Stop",
                    "kind": "llm",
                    "transcript_path": secret_transcript.display().to_string(),
                    "transcriptPath": secret_transcript.display().to_string(),
                    "attributes": {
                        "event": "Stop",
                        "harness": "claude",
                        "transcript_path": secret_transcript.display().to_string(),
                        "transcriptPath": secret_transcript.display().to_string(),
                    }
                }),
            )
            .await
            .unwrap();
        assert!(
            ingest_resp.get("error").is_none(),
            "remote trace.ingest should succeed without reading local transcript: {ingest_resp}"
        );

        let listed = cli
            .call("trace.list", json!({ "harness": "claude", "limit": 10 }))
            .await
            .unwrap();
        let serialized = serde_json::to_string(&listed).unwrap();
        assert!(
            !serialized.contains("SECRET_LOCAL_PROMPT_DO_NOT_LEAK"),
            "remote trace.ingest leaked local transcript prompt: {serialized}"
        );
        assert!(
            !serialized.contains("SECRET_LOCAL_REPLY_DO_NOT_LEAK"),
            "remote trace.ingest leaked local transcript reply: {serialized}"
        );
        assert!(
            !serialized.contains("victim.jsonl"),
            "remote trace.ingest retained transcript_path: {serialized}"
        );

        // 4. macOS file_watch path denylist & symlinked non-existent parent canonicalization
        for denied in ["/private/etc/hosts", "/System/Library", "/private/var/db/shadow"] {
            assert!(
                validate_control_file_watch_paths(&[denied.to_string()], &data_dir).is_err(),
                "expected denylist rejection for {denied}"
            );
        }
        #[cfg(unix)]
        {
            let sym_to_etc = tmp.path().join("etc_link");
            std::os::unix::fs::symlink("/etc", &sym_to_etc).unwrap();
            assert!(
                validate_control_file_watch_paths(
                    &[sym_to_etc.join("nonexistent_future_file").display().to_string()],
                    &data_dir
                )
                .is_err(),
                "non-existent file under symlinked /etc parent must be rejected"
            );
        }

        // 5. macOS ps parser handles arbitrary whitespace padding
        let (p, pp, cmd) = parse_ps_pid_ppid_cmd("  1024   512 /opt/homebrew/bin/opencode run").unwrap();
        assert_eq!(p, 1024);
        assert_eq!(pp, 512);
        assert_eq!(cmd, "/opt/homebrew/bin/opencode run");

        drop(mesh_cli);
        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn daemon_security_hardening_c1_c4_c5_flow_l6_h2_and_remote_sandbox_eval() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let daemon = RunningDaemon::start_with_options(
            &data_dir,
            &run_dir,
            DaemonMtlsOptions::default(),
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        daemon.register_starter_bundles();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Start two distinct runs to test cross-run & sibling-seat isolation
        let run1 = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": repo_dir.display().to_string(), "requirements": "run1" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap()["result"]["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let run2 = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "version": "1.0.0",
                    "inputs": { "repo": repo_dir.display().to_string(), "requirements": "run2" },
                    "auto_execute": false
                }),
            )
            .await
            .unwrap()["result"]["run_id"]
            .as_str()
            .unwrap()
            .to_string();

        let r1_planner = format!("{run1}:planner");
        let r1_reviewer = format!("{run1}:reviewer");
        let r2_planner = format!("{run2}:planner");
        {
            let mut st = daemon.state.store.lock().unwrap();
            st.register_agent_instance(&r1_planner, "mock", "tok_r1_planner")
                .unwrap();
            st.register_agent_instance(&r1_reviewer, "mock", "tok_r1_reviewer")
                .unwrap();
            st.register_agent_instance(&r2_planner, "mock", "tok_r2_planner")
                .unwrap();
        }

        let mut adapter_p1 = ControlClient::connect_adapter(&run_dir, &r1_planner, "tok_r1_planner")
            .await
            .unwrap();
        let mut adapter_r1 =
            ControlClient::connect_adapter(&run_dir, &r1_reviewer, "tok_r1_reviewer")
                .await
                .unwrap();
        let mut adapter_p2 = ControlClient::connect_adapter(&run_dir, &r2_planner, "tok_r2_planner")
            .await
            .unwrap();

        // ── C1: msg.send from ClientRole::Adapter rejects raw host panes, orchestrator:main, & foreign runs ──
        for bad_target in [
            "orchestrator:main",
            "orchestrator",
            "pane-abc123",
            "m1:w1:t1:pabc",
            "w1:t1:pabc",
            "p9x2",
            r2_planner.as_str(),
            "control",
        ] {
            let resp = adapter_p1
                .call(
                    "msg.send",
                    json!({ "to_target": bad_target, "text": "hello" }),
                )
                .await
                .unwrap();
            assert_eq!(
                resp["error"]["code"], ERR_FORBIDDEN_SCOPE,
                "C1: adapter msg.send to '{bad_target}' MUST be forbidden: {resp}"
            );
        }
        // Same-run sibling seat msg.send MUST still succeed
        let ok_sibling_msg = adapter_p1
            .call(
                "msg.send",
                json!({ "to_target": r1_reviewer, "text": "please review" }),
            )
            .await
            .unwrap();
        assert!(
            ok_sibling_msg["result"]["msg_id"].is_string(),
            "same-run sibling msg.send should succeed: {ok_sibling_msg}"
        );

        // ── C4a: flow.apply NEVER downgrades an existing control_only: true queue to false ──
        cli.call(
            "queue.create",
            json!({ "name": "ctrl-protected-q", "control_only": true }),
        )
        .await
        .unwrap();
        let ctrl_apply = cli
            .call(
                "flow.apply",
                json!({
                    "spec": {
                        "name": "ctrl-reapply-flow",
                        "queues": [{ "name": "ctrl-protected-q", "control_only": false }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(ctrl_apply["result"]["ok"], true);
        let q_after = cli
            .call("queue.get", json!({ "queue": "ctrl-protected-q" }))
            .await
            .unwrap();
        assert_eq!(
            q_after["result"]["queue"]["control_only"], true,
            "C4: flow.apply MUST NOT downgrade control_only: true queue to false"
        );

        // Control creates control_only queue inside planner's prefix; adapter MUST NOT downgrade it
        let p1_slug = canonical_seat_slug(&r1_planner);
        let p1_locked_q = format!("agent:{p1_slug}:locked");
        let p1_own_q = format!("agent:{p1_slug}:own-q");
        cli.call(
            "queue.create",
            json!({ "name": p1_locked_q, "control_only": true }),
        )
        .await
        .unwrap();
        let adp_downgrade = adapter_p1
            .call(
                "flow.apply",
                json!({
                    "spec": {
                        "name": format!("agent:{p1_slug}:hijack"),
                        "queues": [{ "name": p1_locked_q }]
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(adp_downgrade["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let locked_after = cli
            .call("queue.get", json!({ "queue": p1_locked_q }))
            .await
            .unwrap();
        assert_eq!(locked_after["result"]["queue"]["control_only"], true);

        // ── C4b: Adapter ownership strictly scoped to exact seat_id (not sibling or same-slug other-run seat) ──
        let run_ns_q = adapter_p1
            .call("queue.create", json!({ "name": format!("run:{run1}:shared") }))
            .await
            .unwrap();
        assert_eq!(
            run_ns_q["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "C4: adapter must not create shared run:<run_id>:* queue"
        );
        let p1_q = adapter_p1
            .call("queue.create", json!({ "name": p1_own_q }))
            .await
            .unwrap();
        assert_eq!(p1_q["result"]["queue"]["owner_seat_id"], r1_planner);
        // Same-role seat in ANOTHER run (`run2:planner`) MUST NOT access or overwrite `run1:planner`'s queue!
        let p2_hijack = adapter_p2
            .call("queue.push", json!({ "queue": p1_own_q, "payload": {} }))
            .await
            .unwrap();
        assert_eq!(
            p2_hijack["error"]["code"], ERR_FORBIDDEN_SCOPE,
            "C4: run2:planner must NOT access run1:planner's owned queue"
        );
        let p2_overwrite = adapter_p2
            .call("queue.create", json!({ "name": p1_own_q }))
            .await
            .unwrap();
        assert_eq!(p2_overwrite["error"]["code"], ERR_FORBIDDEN_SCOPE);
        let r1_del_p1 = adapter_r1
            .call("queue.delete", json!({ "queue": p1_own_q }))
            .await
            .unwrap();
        assert_eq!(r1_del_p1["error"]["code"], ERR_FORBIDDEN_SCOPE);

        // ── C4c: flow.delete --cascade NEVER deletes another flow's shared queue or pre-existing standalone queue ──
        cli.call("queue.create", json!({ "name": "standalone-host-q" }))
            .await
            .unwrap();
        cli.call(
            "flow.apply",
            json!({
                "spec": {
                    "name": "flow-alpha",
                    "queues": [{ "name": "alpha-owned-q" }]
                }
            }),
        )
        .await
        .unwrap();
        cli.call(
            "flow.apply",
            json!({
                "spec": {
                    "name": "flow-beta",
                    "queues": [
                        { "name": "alpha-owned-q" },
                        { "name": "standalone-host-q" },
                        { "name": "beta-owned-q" }
                    ]
                }
            }),
        )
        .await
        .unwrap();
        let del_beta = cli
            .call("flow.delete", json!({ "name": "flow-beta", "cascade": true }))
            .await
            .unwrap();
        assert_eq!(del_beta["result"]["deleted"], true);
        assert_eq!(
            del_beta["result"]["deleted_resources"]["queues"],
            json!(["beta-owned-q"])
        );
        // Both alpha-owned-q and standalone-host-q MUST survive!
        assert!(
            cli.call("queue.get", json!({ "queue": "alpha-owned-q" }))
                .await
                .unwrap()["result"]["queue"]["name"]
                == "alpha-owned-q"
        );
        assert!(
            cli.call("queue.get", json!({ "queue": "standalone-host-q" }))
                .await
                .unwrap()["result"]["queue"]["name"]
                == "standalone-host-q"
        );

        // ── CRATES-FLOW-L6: Reject static plaintext secret headers in flow.apply adapters[].headers ──
        for secret_hdr in [
            "Authorization",
            "Proxy-Authorization",
            "X-API-Key",
            "Api-Key",
            "X-Auth-Token",
            "Cookie",
        ] {
            let l6_res = cli
                .call(
                    "flow.apply",
                    json!({
                        "spec": {
                            "name": "sec-l6-flow",
                            "adapters": [{
                                "name": "sec-l6-api",
                                "url": "https://example.com/api",
                                "headers": { secret_hdr: "plaintext-secret-value-123" }
                            }]
                        }
                    }),
                )
                .await
                .unwrap();
            assert_eq!(
                l6_res["error"]["code"], ERR_INVALID_PARAMS,
                "CRATES-FLOW-L6: header '{secret_hdr}' MUST be rejected: {l6_res}"
            );
        }

        // ── CRATES-FLOW-H2: Transactional partial-apply rollback leaves ZERO orphaned resources ──
        let partial_yaml = r#"
name: sec-partial-flow
queues:
  - name: sec-orphan-q
loops:
  - name: sec-bad-loop
    kind: queue_consumer
    source:
      queue: sec-orphan-q
    filter:
      kind: rule
      path: "..bad..path.."
      op: eq
      value: 1
    action:
      kind: queue_push
      target_queue: sec-orphan-q
"#;
        let partial_res = cli
            .call("flow.apply", json!({ "manifest_yaml": partial_yaml }))
            .await
            .unwrap();
        assert!(
            partial_res.get("error").is_some(),
            "invalid loop filter must fail flow.apply"
        );
        let orphan_check = cli
            .call("queue.get", json!({ "queue": "sec-orphan-q" }))
            .await
            .unwrap();
        assert_eq!(
            orphan_check["error"]["code"], ERR_NOT_FOUND,
            "CRATES-FLOW-H2: sec-orphan-q MUST be rolled back and not left orphaned: {orphan_check}"
        );

        // ── C5: validate_and_scope_adapter_loop enforces agent_target == scope.seat_id for agent_message & implicit actions ──
        let c5_agent_msg_foreign = adapter_p1
            .call(
                "loop.create",
                json!({
                    "name": format!("agent:{p1_slug}:c5-msg-foreign"),
                    "kind": "queue_consumer",
                    "source": { "queue": p1_own_q },
                    "action": { "kind": "agent_message", "agent_target": "orchestrator:main" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(c5_agent_msg_foreign["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let c5_agent_msg_omitted = adapter_p1
            .call(
                "loop.create",
                json!({
                    "name": format!("agent:{p1_slug}:c5-msg-omitted"),
                    "kind": "queue_consumer",
                    "source": { "queue": p1_own_q },
                    "action": { "kind": "agent_message" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(c5_agent_msg_omitted["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let c5_implicit_foreign = adapter_p1
            .call(
                "loop.create",
                json!({
                    "name": format!("agent:{p1_slug}:c5-implicit-foreign"),
                    "kind": "queue_consumer",
                    "source": { "queue": p1_own_q },
                    "action": { "agent_target": r1_reviewer }
                }),
            )
            .await
            .unwrap();
        assert_eq!(c5_implicit_foreign["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let c5_self_loop = format!("agent:{p1_slug}:c5-msg-self");
        let c5_agent_msg_self = adapter_p1
            .call(
                "loop.create",
                json!({
                    "name": c5_self_loop,
                    "kind": "queue_consumer",
                    "source": { "queue": p1_own_q },
                    "action": { "kind": "agent_message", "agent_target": r1_planner }
                }),
            )
            .await
            .unwrap();
        assert_eq!(c5_agent_msg_self["result"]["loop"]["name"], c5_self_loop);

        // ── Remote mesh eval.run.start & eval.run reject sandbox evaluators unconditionally ──
        let sock_path = run_dir.join("control.sock");
        let token = fs::read_to_string(run_dir.join("control.token"))
            .unwrap()
            .trim()
            .to_string();
        let mut mesh_cli = ControlClient::connect_raw(&sock_path).await.unwrap();
        let mesh_hello = mesh_cli
            .call(
                "auth.hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "role": "cli",
                    "client_name": "mesh-peer-eval",
                    "control_token": token,
                }),
            )
            .await
            .unwrap();
        assert_eq!(mesh_hello["result"]["authenticated"], true);
        let remote_sandbox_start = mesh_cli
            .call(
                "eval.run.start",
                json!({
                    "dataset_id": "ds1",
                    "evaluators": [{ "name": "cmd", "kind": "sandbox", "command": "id" }]
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_sandbox_start["error"]["code"], ERR_FORBIDDEN_SCOPE);

        let remote_sandbox_eval = mesh_cli
            .call(
                "eval.run",
                json!({
                    "bundle_id": "lattice.coding-pcr",
                    "evaluators": [{ "kind": "sandbox", "command": "id" }]
                }),
            )
            .await
            .unwrap();
        assert_eq!(remote_sandbox_eval["error"]["code"], ERR_FORBIDDEN_SCOPE);

        drop(mesh_cli);
        drop(adapter_p2);
        drop(adapter_r1);
        drop(adapter_p1);
        drop(cli);
        daemon.shutdown().await;
    }

    #[test]
    fn effective_mtls_defaults_to_fail_shut_until_required_turned_off() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Storage::open(&tmp.path().join("state")).unwrap();

        // 1. mTLS off -> enabled=false, required=false
        let off = resolve_effective_mtls_options(&store, &DaemonMtlsOptions::default());
        assert!(!off.enabled);
        assert!(!off.required);

        // 2. Enabling mTLS via CLI --mtls (without --mtls-allow-fallback) -> FAIL-SHUT (required=true)
        let cli_on = resolve_effective_mtls_options(
            &store,
            &DaemonMtlsOptions {
                enabled: true,
                ..Default::default()
            },
        );
        assert!(cli_on.enabled);
        assert!(cli_on.required, "mTLS ON must default to fail-shut");

        // 3. Enabling mTLS via persisted settings without mtls_required -> FAIL-SHUT (required=true)
        store
            .save_settings(&json!({ "mtls_enabled": true }))
            .unwrap();
        let saved_on = resolve_effective_mtls_options(&store, &DaemonMtlsOptions::default());
        assert!(saved_on.enabled);
        assert!(saved_on.required, "persisted mtls_enabled=true must default to fail-shut");

        // 4. Explicitly setting mtls_required=false -> permits fallback (required=false)
        store
            .save_settings(&json!({ "mtls_enabled": true, "mtls_required": false }))
            .unwrap();
        let saved_opt = resolve_effective_mtls_options(&store, &DaemonMtlsOptions::default());
        assert!(saved_opt.enabled);
        assert!(!saved_opt.required, "explicit mtls_required=false turns fail-shut off");

        // 5. CLI --mtls-allow-fallback explicitly turns fail-shut off
        let cli_fb = resolve_effective_mtls_options(
            &store,
            &DaemonMtlsOptions {
                enabled: true,
                allow_fallback: true,
                ..Default::default()
            },
        );
        assert!(cli_fb.enabled);
        assert!(!cli_fb.required);
    }

    #[tokio::test]
    async fn mcp_http_multiplexed_targeting_check_inbox_explicit_seat_and_delete_session() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let run_dir = tmp.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();
        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Open workspace with `oc-architect` and `oc-backend` panes
        let ws = cli
            .call(
                "session.workspace.open",
                json!({ "name": "test-ws", "cwd": "/tmp" }),
            )
            .await
            .unwrap();
        let ws_id = ws["result"]["workspace_id"].as_str().unwrap().to_string();
        let tab_id = ws["result"]["tab_id"].as_str().unwrap().to_string();
        let arch = cli
            .call(
                "session.pane.open",
                json!({ "workspace_id": ws_id, "tab_id": tab_id, "name": "oc-architect", "program": "/bin/sh", "cwd": "/tmp" }),
            )
            .await
            .unwrap();
        let arch_seat = arch["result"]["seat_id"].as_str().unwrap().to_string();
        let back = cli
            .call(
                "session.pane.open",
                json!({ "workspace_id": ws_id, "tab_id": tab_id, "name": "oc-backend", "program": "/bin/sh", "cwd": "/tmp" }),
            )
            .await
            .unwrap();
        let back_seat = back["result"]["seat_id"].as_str().unwrap().to_string();

        let mcp_info: Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("mcp.json")).unwrap(),
        )
        .unwrap();
        let port = mcp_info["port"].as_u64().unwrap() as u16;
        let token = mcp_info["token"].as_str().unwrap().to_string();

        async fn mcp_req(
            port: u16,
            token: &str,
            method: &str,
            session_id: Option<&str>,
            body: Option<Value>,
        ) -> (u16, Option<String>, Value) {
            use tokio::io::AsyncReadExt;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let payload = body.map(|b| b.to_string()).unwrap_or_default();
            let sid_hdr = session_id
                .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n{sid_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let s = String::from_utf8_lossy(&raw);
            let (hdrs, body_str) = s.split_once("\r\n\r\n").unwrap_or((&s, "{}"));
            let status: u16 = hdrs
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            let out_sid = hdrs.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            });
            let json_body: Value = serde_json::from_str(body_str).unwrap_or_else(|_| json!({}));
            (status, out_sid, json_body)
        }

        // 1) Initialize ONE shared MCP session (like `opencode serve --service`)
        let (st, sid, _) = mcp_req(
            port,
            &token,
            "POST",
            None,
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })),
        )
        .await;
        assert_eq!(st, 200);
        let sid = sid.expect("expected Mcp-Session-Id header");

        // 2) First agent claims `architect` -> binds to `oc-architect`
        let (st, _, r1) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "whoami", "arguments": { "name": "architect" } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert!(r1["result"]["content"][0]["text"].as_str().unwrap().contains(&arch_seat));

        // 3) Second agent on the SAME Mcp-Session-Id claims `backend` -> binds to `oc-backend`, MUST NOT rename `oc-architect`!
        let (st, _, r2) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "whoami", "arguments": { "name": "backend" } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert!(r2["result"]["content"][0]["text"].as_str().unwrap().contains(&back_seat));

        // 4) `backend` sends to short role name `"architect"` -> resolves to `oc-architect` (`arch_seat`)!
        let (st, _, r3) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "send_message",
                    "arguments": { "to": "architect", "message": "hello architect from backend", "lane": "backend" }
                }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert_ne!(r3["result"]["isError"].as_bool(), Some(true), "send_message failed: {r3}");
        assert!(r3["result"]["content"][0]["text"].as_str().unwrap().contains(&arch_seat));

        // 5) Shared multiplexed session safety guard:
        //    - `whoami` on the shared session annotates `multiplexed_session: true` + `compact` omits duplicate arrays
        //    - Unpinned `check_inbox({})` on a shared session forces `auto_ack = false` (does NOT swallow unread msgs!)
        //    - `check_inbox({ strict_identity: true })` errors cleanly when unpinned on a shared session
        //    - `inbox_peek({ as_seat: "architect" })` peeks without acking; `check_inbox({ as_seat: "architect" })` reads & acks!
        let r2_body: Value = serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(r2_body["multiplexed_session"].as_bool(), Some(true), "expected multiplexed_session flag: {r2_body}");
        assert!(r2_body.get("peers").is_none(), "compact whoami should omit duplicate peers array");

        let (st, _, r_strict) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 41, "method": "tools/call",
                "params": { "name": "check_inbox", "arguments": { "strict_identity": true } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(r_strict["result"]["isError"].as_bool(), Some(true), "strict_identity should reject unpinned shared session");

        let (st, _, r_unpinned) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 42, "method": "tools/call",
                "params": { "name": "check_inbox", "arguments": { "unread_only": true } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        let unpinned_body: Value = serde_json::from_str(r_unpinned["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(unpinned_body["auto_ack_disabled_for_shared_session"].as_bool(), Some(true));

        // `inbox_peek({ as_seat: "architect" })` resolves semantic name -> `arch_seat` and peeks WITHOUT acking!
        let (st, _, r_peek) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 43, "method": "tools/call",
                "params": { "name": "inbox_peek", "arguments": { "as_seat": "architect" } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert!(r_peek["result"]["content"][0]["text"].as_str().unwrap().contains("hello architect from backend"));

        // `list_teammates({ as_seat: "architect", compact: true })` omits duplicate `agents`/`matches` arrays!
        let (st, _, r_list) = mcp_req(
            port,
            &token,
            "POST",
            Some(&sid),
            Some(json!({
                "jsonrpc": "2.0", "id": 44, "method": "tools/call",
                "params": { "name": "list_teammates", "arguments": { "as_seat": "architect", "compact": true } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        let list_body: Value = serde_json::from_str(r_list["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(list_body["self"]["seat_id"].as_str(), Some(arch_seat.as_str()));
        assert!(list_body.get("agents").is_none() && list_body.get("matches").is_none());

        // 6) Fresh stateless MCP request calls `check_inbox({ as_seat: "architect" })` -> reads & acks!
        let (st, _, r4) = mcp_req(
            port,
            &token,
            "POST",
            None,
            Some(json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "check_inbox", "arguments": { "as_seat": "architect", "unread_only": true } }
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert_ne!(r4["result"]["isError"].as_bool(), Some(true), "check_inbox failed: {r4}");
        assert!(r4["result"]["content"][0]["text"].as_str().unwrap().contains("hello architect from backend"));

        // 7) HTTP DELETE /mcp terminates session cleanly with 200 OK (no 404 warnings)
        let (st, _, r5) = mcp_req(port, &token, "DELETE", Some(&sid), None).await;
        assert_eq!(st, 200);
        assert_eq!(r5["terminated"], true);

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn seat_auto_shutdown_and_4way_pane_seat_communication() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let run_dir = dir.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1) Start built-in `lattice.single-agent-investigate` with `mock` harness and execute to completion:
        //    proves every worker seat AND the coordinator PTY are automatically shut down
        //    and immediately unreferenced from `seat.list` once finished!
        cli.call("registry.register_examples", json!({}))
            .await
            .unwrap();
        let started = cli
            .call(
                "bundle.start",
                json!({
                    "bundle_id": "lattice.single-agent-investigate",
                    "inputs": { "question": "Quick auto-shutdown check", "repo": dir.path().display().to_string() },
                    "harness_override": "mock"
                }),
            )
            .await
            .unwrap();
        let run_id = started["result"]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("expected run_id, got {started}"))
            .to_string();

        // Wait for mock bundle run to complete (typically < 250ms)
        let mut final_status = String::new();
        for _ in 0..80 {
            let g = cli
                .call("bundle.get", json!({ "run_id": run_id }))
                .await
                .unwrap();
            final_status = g["result"]["status"].as_str().unwrap_or("").to_string();
            if matches!(final_status.as_str(), "completed" | "failed" | "cancelled") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(final_status, "completed", "mock run should complete cleanly");

        // Immediately after completion:
        // (a) ZERO active seats remain in the lock-free engine registry
        assert!(
            daemon.state.engine.active_seats_snapshot().is_empty(),
            "active_seats must be empty after run completes"
        );
        // (b) ZERO run_* PTYs (neither coordinator nor worker) remain alive in PtyManager
        let live_run_ptys: Vec<String> = daemon
            .state
            .pty
            .live_seat_ids()
            .into_iter()
            .filter(|s| s.starts_with(&format!("{run_id}:")))
            .collect();
        assert!(
            live_run_ptys.is_empty(),
            "all run PTYs (including coordinator) must be shut down on completion: {live_run_ptys:?}"
        );
        // (c) Default `seat.list` (used by Web UI Agents dropdown) returns 0 expired seats
        let active_seats_rpc = cli
            .call("seat.list", json!({ "run_id": run_id }))
            .await
            .unwrap();
        assert_eq!(
            active_seats_rpc["result"]["seats"].as_array().unwrap().len(),
            0,
            "default seat.list must immediately unreference completed seats: {active_seats_rpc}"
        );
        // (d) Historical `seat.list { include_inactive: true }` still preserves audit records with terminal status
        let all_seats_rpc = cli
            .call(
                "seat.list",
                json!({ "run_id": run_id, "include_inactive": true }),
            )
            .await
            .unwrap();
        let all_seats = all_seats_rpc["result"]["seats"].as_array().unwrap();
        assert!(all_seats.len() >= 2, "expected coordinator + worker historical seats: {all_seats_rpc}");
        for s in all_seats {
            assert_eq!(s["status"].as_str(), Some("completed"), "seat must be terminal completed: {s}");
            assert_eq!(s["pty_alive"].as_bool(), Some(false), "seat pty_alive must be false: {s}");
        }

        // 2) Full 4-way communication matrix: Pane -> Seat, Seat -> Pane, Seat -> Seat, and Pane -> Pane
        let ws = cli
            .call(
                "session.workspace.open",
                json!({ "name": "ws-4way", "cwd": dir.path() }),
            )
            .await
            .unwrap();
        let ws_id = ws["result"]["workspace_id"].as_str().unwrap().to_string();
        let tab_id = ws["result"]["tab_id"].as_str().unwrap().to_string();
        let pane_a_resp = cli
            .call(
                "session.pane.open",
                json!({ "workspace_id": ws_id, "tab_id": tab_id, "name": "oc-lead", "program": "/bin/sh", "cwd": dir.path() }),
            )
            .await
            .unwrap();
        let pane_a_seat = pane_a_resp["result"]["seat_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Register two live active Bundle Seats in the engine registry
        let seat_inv = "run_4way:investigator";
        let seat_rev = "run_4way:reviewer";
        daemon.state.engine.register_active_seat(
            "run_4way",
            seat_inv,
            "investigator",
            "opencode",
            "running",
            None,
        );
        daemon.state.engine.register_active_seat(
            "run_4way",
            seat_rev,
            "reviewer",
            "opencode",
            "running",
            None,
        );

        // Discovery from pane MUST see both live orchestrator seats
        let peers = cli
            .call("msg.peers", json!({ "seat_id": pane_a_seat }))
            .await
            .unwrap();
        let peer_arr = peers["result"]["peers"].as_array().unwrap();
        assert!(
            peer_arr.iter().any(|p| p["seat_id"] == seat_inv && p["kind"] == "seat"),
            "Pane msg.peers must discover active seat investigator: {peers}"
        );
        assert!(
            peer_arr.iter().any(|p| p["seat_id"] == seat_rev && p["kind"] == "seat"),
            "Pane msg.peers must discover active seat reviewer: {peers}"
        );

        // (a) Pane -> Seat (short role name with strict_target: true)
        let p2s = cli
            .call(
                "msg.send",
                json!({
                    "from_seat": pane_a_seat,
                    "to_target": "investigator",
                    "text": "pane-to-seat-ping",
                    "strict_target": true,
                    "delivery_mode": "mailbox"
                }),
            )
            .await
            .unwrap();
        assert!(p2s["result"]["msg_id"].is_string(), "Pane->Seat send failed: {p2s}");
        assert_eq!(p2s["result"]["message"]["to_target"].as_str(), Some(seat_inv));

        let inv_inbox = cli
            .call("msg.inbox", json!({ "seat_id": seat_inv, "status": "pending" }))
            .await
            .unwrap();
        assert!(
            inv_inbox["result"]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "pane-to-seat-ping"),
            "Seat investigator did not receive Pane->Seat message: {inv_inbox}"
        );

        // (b) Seat -> Pane (by pane name with strict_target: true)
        let s2p = cli
            .call(
                "msg.send",
                json!({
                    "from_seat": seat_inv,
                    "to_target": "oc-lead",
                    "text": "seat-to-pane-pong",
                    "strict_target": true,
                    "delivery_mode": "mailbox"
                }),
            )
            .await
            .unwrap();
        assert!(s2p["result"]["msg_id"].is_string(), "Seat->Pane send failed: {s2p}");

        let pane_inbox = cli
            .call("msg.inbox", json!({ "seat_id": pane_a_seat, "status": "pending" }))
            .await
            .unwrap();
        assert!(
            pane_inbox["result"]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "seat-to-pane-pong"),
            "Pane oc-lead did not receive Seat->Pane message: {pane_inbox}"
        );

        // (c) Seat -> Seat (same-run short role alias with strict_target: true)
        let s2s = cli
            .call(
                "msg.send",
                json!({
                    "from_seat": seat_inv,
                    "to_target": "reviewer",
                    "text": "seat-to-seat-handoff",
                    "strict_target": true,
                    "delivery_mode": "mailbox"
                }),
            )
            .await
            .unwrap();
        assert!(s2s["result"]["msg_id"].is_string(), "Seat->Seat send failed: {s2s}");
        assert_eq!(s2s["result"]["message"]["to_target"].as_str(), Some(seat_rev));

        let rev_inbox = cli
            .call("msg.inbox", json!({ "seat_id": seat_rev, "status": "pending" }))
            .await
            .unwrap();
        assert!(
            rev_inbox["result"]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "seat-to-seat-handoff"),
            "Seat reviewer did not receive Seat->Seat message: {rev_inbox}"
        );

        // (d) Shutting down `investigator` immediately removes it from peer discovery AND rejects strict sends
        daemon.state.engine.shutdown_seat("run_4way", seat_inv, "completed");
        let peers_after = cli
            .call("msg.peers", json!({ "seat_id": pane_a_seat }))
            .await
            .unwrap();
        assert!(
            !peers_after["result"]["peers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["seat_id"] == seat_inv),
            "shut-down seat must immediately vanish from msg.peers: {peers_after}"
        );

        // (e) `pane.respawn` short alias (used by Web UI "Restart shell" button) works identically to `session.pane.respawn`
        let respawn_res = cli
            .call("pane.respawn", json!({ "target": pane_a_seat }))
            .await
            .unwrap();
        assert_eq!(
            respawn_res["result"]["ok"],
            json!(true),
            "pane.respawn alias MUST succeed: {respawn_res}"
        );

        // (f) `session.pane.send_text` with `submit: true` sends text + 100ms settle + Enter (`\r`)
        let send_sub = cli
            .call(
                "session.pane.send_text",
                json!({ "target": pane_a_seat, "text": "echo SEND_TEXT_SUBMIT_OK", "submit": true }),
            )
            .await
            .unwrap();
        assert_eq!(
            send_sub["result"]["submitted"],
            json!(true),
            "session.pane.send_text submit:true MUST report submitted=true: {send_sub}"
        );

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn pane_controller_spawns_waits_reads_stops_and_receives_inbox_from_seat_agents() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let run_dir = dir.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // 1. Create a Controller Pane Agent
        let ws = cli
            .call(
                "session.workspace.open",
                json!({ "name": "ctrl-ws", "cwd": dir.path() }),
            )
            .await
            .unwrap();
        let ws_id = ws["result"]["workspace_id"].as_str().unwrap().to_string();
        let tab_id = ws["result"]["tab_id"].as_str().unwrap().to_string();
        let ctrl_pane = cli
            .call(
                "session.pane.open",
                json!({
                    "workspace_id": ws_id,
                    "tab_id": tab_id,
                    "name": "lead-controller",
                    "program": "/bin/sh",
                    "cwd": dir.path()
                }),
            )
            .await
            .unwrap();
        let ctrl_seat = ctrl_pane["result"]["seat_id"].as_str().unwrap().to_string();

        // 2. Verify MCP initialize returns clear Pane vs Seat vs Messaging instructions
        let init_resp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .await;
        let instr = init_resp["result"]["instructions"].as_str().unwrap_or("");
        assert!(
            instr.contains("PANE AGENTS") && instr.contains("SEAT AGENTS") && instr.contains("MESSAGING"),
            "MCP initialize must explain Pane vs Seat vs Messaging: {init_resp}"
        );

        // 3. Verify `team` MCP exposes all 6 controller `seat_*` tools and `list_teammates` tags panes as `kind: "pane"`
        let tools_resp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .await;
        let tool_names: Vec<&str> = tools_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for required in [
            "seat_spawn",
            "seat_list",
            "seat_status",
            "seat_wait",
            "seat_read",
            "seat_stop",
            "pane_read",
            "send_message",
            "list_teammates",
        ] {
            assert!(
                tool_names.contains(&required),
                "missing expected MCP tool '{required}' in team mode: {tool_names:?}"
            );
        }

        let teammates_resp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "list_teammates", "arguments": { "include_self": true } } }),
        )
        .await;
        let teammates_val: Value =
            serde_json::from_str(teammates_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            teammates_val["self"]["kind"].as_str(),
            Some("pane"),
            "pane agents must be explicitly tagged kind='pane': {teammates_val}"
        );

        // 4. Controller Pane fans out 2 parallel headless Seat Agents via `seat_spawn` (mock harness)
        let sp1 = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "seat_spawn",
                    "arguments": {
                        "role": "researcher",
                        "prompt": "Audit architecture and report findings",
                        "harness": "mock",
                        "cwd": dir.path().display().to_string(),
                        "wait": false,
                        "notify_parent": true
                    }
                }
            }),
        )
        .await;
        let sp1_val: Value =
            serde_json::from_str(sp1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let seat1_id = sp1_val["seat_id"].as_str().unwrap().to_string();
        assert!(seat1_id.starts_with("ctrl_") && seat1_id.ends_with(":researcher"));
        assert_eq!(sp1_val["kind"], "seat");
        assert_eq!(sp1_val["parent_seat"].as_str(), Some(ctrl_seat.as_str()));

        let sp2 = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "seat_spawn",
                    "arguments": {
                        "role": "reviewer",
                        "prompt": "Review security invariants",
                        "harness": "mock",
                        "cwd": dir.path().display().to_string(),
                        "wait": false,
                        "notify_parent": true
                    }
                }
            }),
        )
        .await;
        let sp2_val: Value =
            serde_json::from_str(sp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let seat2_id = sp2_val["seat_id"].as_str().unwrap().to_string();
        assert!(seat2_id.starts_with("ctrl_") && seat2_id.ends_with(":reviewer"));

        // 5. Event-driven `seat_wait` collects BOTH seats cleanly!
        let wait_resp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "seat_wait",
                    "arguments": {
                        "seat_ids": [seat1_id, seat2_id],
                        "wait_all": true,
                        "timeout_ms": 15000
                    }
                }
            }),
        )
        .await;
        let wait_val: Value =
            serde_json::from_str(wait_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(wait_val["ok"], json!(true), "seat_wait failed: {wait_val}");
        assert_eq!(wait_val["completed_count"], json!(2));
        for s in wait_val["seats"].as_array().unwrap() {
            assert_eq!(s["status"], "completed", "seat should be completed: {s}");
            assert_eq!(s["active"], false, "completed seat must auto-shutdown: {s}");
            assert_eq!(s["pty_alive"], false, "completed seat PTY must be killed: {s}");
            assert!(
                s["result"].as_str().is_some_and(|r| !r.is_empty()),
                "completed seat must carry result text: {s}"
            );
        }

        // 6. Active `seat_list` immediately returns 0 lingering seats, while `include_inactive: true` preserves history
        let active_list = cli.call("seat.list", json!({})).await.unwrap();
        assert_eq!(
            active_list["result"]["seats"].as_array().unwrap().len(),
            0,
            "completed controller seats must immediately unreference from active seat.list: {active_list}"
        );
        let hist_list = cli
            .call(
                "seat.list",
                json!({ "parent_seat": ctrl_seat, "include_inactive": true }),
            )
            .await
            .unwrap();
        assert_eq!(hist_list["result"]["seats"].as_array().unwrap().len(), 2);

        // 7. `seat_read` still reads persisted final result & transcripts after auto-shutdown
        let read1 = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "seat_read", "arguments": { "seat_id": seat1_id } }
            }),
        )
        .await;
        let read1_val: Value =
            serde_json::from_str(read1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(read1_val["ok"], json!(true));
        assert!(read1_val["result"].as_str().is_some_and(|s| !s.is_empty()));

        // 8. Controller Pane's inbox AUTOMATICALLY received structured completion messages from BOTH seats!
        let inbox_resp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "check_inbox", "arguments": { "as_seat": ctrl_seat } }
            }),
        )
        .await;
        let inbox_val: Value =
            serde_json::from_str(inbox_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let msgs = inbox_val["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            2,
            "controller pane inbox must auto-receive both seat completion reports: {inbox_val}"
        );
        let lanes: Vec<&str> = msgs.iter().filter_map(|m| m["lane"].as_str()).collect();
        assert!(lanes.contains(&"seat:researcher"), "missing seat:researcher lane: {lanes:?}");
        assert!(lanes.contains(&"seat:reviewer"), "missing seat:reviewer lane: {lanes:?}");

        // 9. Synchronous `seat_spawn(wait=true)` works in 1 call too!
        let sync_sp = mcp_http::handle_mcp_jsonrpc_for_test(
            &daemon.state,
            "team",
            Some(&ctrl_seat),
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "seat_spawn",
                    "arguments": {
                        "role": "sync-check",
                        "prompt": "Quick sync check",
                        "harness": "mock",
                        "cwd": dir.path().display().to_string(),
                        "wait": true,
                        "notify_parent": false
                    }
                }
            }),
        )
        .await;
        let sync_val: Value =
            serde_json::from_str(sync_sp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(sync_val["ok"], json!(true), "sync seat_spawn failed: {sync_val}");
        assert_eq!(sync_val["waited"], json!(true));
        assert_eq!(sync_val["status"], "completed");

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn agent_tell_defaults_wake_agent_true_and_wakes_idle_mcp_pane() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let run_dir = dir.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();
        let ws = cli
            .call(
                "session.workspace.open",
                json!({ "name": "wake-ws", "cwd": dir.path() }),
            )
            .await
            .unwrap();
        let ws_id = ws["result"]["workspace_id"].as_str().unwrap().to_string();
        let tab_id = ws["result"]["tab_id"].as_str().unwrap().to_string();
        let opened = cli
            .call(
                "session.pane.open",
                json!({
                    "workspace_id": ws_id,
                    "tab_id": tab_id,
                    "name": "idle-opencode",
                    "program": "/bin/sh",
                    "args": ["-c", "cat"],
                    "cwd": dir.path(),
                }),
            )
            .await
            .unwrap();
        let seat_id = opened["result"]["seat_id"]
            .as_str()
            .expect("seat_id")
            .to_string();

        // Simulate OpenCode / Claude connected to MCP `team` server
        let _mcp_guard = daemon.state.mailbox_hub.register_mcp_session(&seat_id);

        // 1. Default `agent.tell` (NO `wake_agent` field passed!) MUST default wake_agent=true
        //    and report `wakeup_method: "mailbox_with_idle_nudge"`.
        let tell_resp = cli
            .call(
                "agent.tell",
                json!({
                    "target": seat_id,
                    "from": "controller-pane",
                    "message": "Spawn two seat agents and build the todo app",
                    "payload": { "idle_grace_ms": 80 },
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            tell_resp["result"]["wakeup_method"],
            json!("mailbox_with_idle_nudge"),
            "agent.tell must wake idle MCP panes by default! resp={tell_resp}"
        );
        let msg_id = tell_resp["result"]["msg_id"].as_str().unwrap().to_string();

        // Wait for the background message pump to wake the idle agent PTY automatically!
        let mut woke = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok((snap, _)) = daemon.state.pty.snapshot(&seat_id) {
                let txt: String = snap
                    .grid
                    .iter()
                    .flat_map(|r| r.iter().map(|c| c.text.as_str()))
                    .collect();
                if txt.contains("Call check_inbox() to read and reply.") && txt.contains(&msg_id) {
                    woke = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            woke,
            "idle MCP agent PTY was NOT automatically woken by default agent.tell!"
        );

        // 2. Explicit `no_reply_needed: true` MUST stay silent (`mailbox_hook`, wake_agent=false)
        let fyi_resp = cli
            .call(
                "msg.send",
                json!({
                    "to_seat": seat_id,
                    "from_seat": "controller-pane",
                    "text": "Closing FYI only",
                    "no_reply_needed": true,
                    "no_pty_inject": true,
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            fyi_resp["result"]["wakeup_method"],
            json!("mailbox_hook"),
            "no_reply_needed=true must NOT trigger wake nudge: {fyi_resp}"
        );

        drop(cli);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn parallel_controller_seat_spawns_never_collide_or_cancel_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let run_dir = dir.path().join("run");
        let daemon = RunningDaemon::start(&data_dir, &run_dir).unwrap();

        let mut cli = ControlClient::connect_and_auth_cli(&run_dir, "cli")
            .await
            .unwrap();

        // Verify native Rust `session.workspace.list` & `agent.open` work directly on daemon
        let ws_list = cli.call("session.workspace.list", json!({})).await.unwrap();
        assert_eq!(ws_list["result"]["ok"], json!(true), "ws_list={ws_list}");
        let opened = cli
            .call(
                "agent.open",
                json!({
                    "harness": "/bin/sh",
                    "name": "ctrl-agent",
                    "cwd": dir.path(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(opened["result"]["ok"], json!(true), "agent.open={opened}");

        // Spawn 5 controller seats back-to-back in <10ms (same 65s UUIDv7 bucket!)
        let roles = ["backend", "frontend", "reviewer", "tester", "docs"];
        let mut seat_ids = Vec::new();
        let mut run_ids = std::collections::HashSet::new();
        for role in roles {
            let sp = cli
                .call(
                    "seat.spawn",
                    json!({
                        "role": role,
                        "prompt": format!("Complete {role} task"),
                        "harness": "mock",
                        "cwd": dir.path().display().to_string(),
                        "notify_parent": false,
                    }),
                )
                .await
                .unwrap();
            assert_eq!(sp["result"]["ok"], json!(true), "spawn {role}: {sp}");
            let sid = sp["result"]["seat_id"].as_str().unwrap().to_string();
            let rid = sp["result"]["run_id"].as_str().unwrap().to_string();
            assert!(
                run_ids.insert(rid.clone()),
                "COLLISION! Duplicate run_id {rid} for concurrent seat {sid}"
            );
            seat_ids.push(sid);
        }

        // Wait for all 5 in one event-driven `seat.wait` call (NO schedulers!)
        let waited = cli
            .call(
                "seat.wait",
                json!({ "seat_ids": seat_ids, "wait_all": true, "timeout_ms": 15000 }),
            )
            .await
            .unwrap();
        assert_eq!(waited["result"]["timed_out"], json!(false), "waited={waited}");
        assert_eq!(waited["result"]["completed_count"], json!(5), "waited={waited}");
        let seats = waited["result"]["seats"].as_array().unwrap();
        assert_eq!(seats.len(), 5);
        for s in seats {
            assert_eq!(
                s["status"],
                json!("completed"),
                "seat must complete without mutual cancellation: {s}"
            );
        }

        drop(cli);
        daemon.shutdown().await;
    }
}
