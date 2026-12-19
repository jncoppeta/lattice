use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
use lattice_core::validate::SchemaRegistry;
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION, sha256_hex};
use lattice_ipc::{
    ERR_BUNDLE_VALIDATION_FAILED, ERR_CONFLICT, ERR_FORBIDDEN_SCOPE, ERR_INVALID_PARAMS,
    ERR_METHOD_NOT_FOUND, ERR_NOT_FOUND, ERR_PARSE, ERR_PAYLOAD_TOO_LARGE, ERR_UNAUTHENTICATED,
    ERR_VERSION_IMMUTABLE, MAX_JSONRPC_LINE_BYTES, jsonrpc_err, jsonrpc_ok, verify_same_user_peer,
};
use lattice_pty::{PtyManager, PtySpawnSpec, spawn_pty_socket_server};
use lattice_runtime::{
    EvalError, ExecutionEngine, GuardrailDecision, OrchestratorSeat, RuntimeError,
    run_local_evaluation, suggest_bundles, verify_bundle_mutation_guardrails,
};
use lattice_storage::{
    CronScheduleInput, MemoryInput, MemoryStore, Storage, StorageError,
};
use serde_json::{Value, json};

pub mod cli;
mod session;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use uuid::Uuid;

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
    control_task: tokio::task::JoinHandle<()>,
    pty_task: tokio::task::JoinHandle<()>,
    cron_task: tokio::task::JoinHandle<()>,
}

impl RunningDaemon {
    pub fn start(data_dir: &Path, runtime_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        fs::create_dir_all(runtime_dir)?;
        fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700))?;

        let store = Storage::open(data_dir)?;
        let _unacked = store.recover_unacked_outbox_count()?;
        let token_seed = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let control_token = sha256_hex(token_seed.as_bytes());

        let token_path = runtime_dir.join("control.token");
        fs::write(&token_path, format!("{control_token}\n"))?;
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))?;

        let pid_path = runtime_dir.join("daemon.pid");
        fs::write(&pid_path, format!("{}\n", std::process::id()))?;
        fs::set_permissions(&pid_path, fs::Permissions::from_mode(0o600))?;

        let sock_path = runtime_dir.join("control.sock");
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

        let store_arc = Arc::new(Mutex::new(store));
        let schemas = Arc::new(SchemaRegistry::new());
        let pty = PtyManager::new();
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
            .unwrap_or_else(|| "codex".to_string());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let orchestrator = OrchestratorSeat::new(
            default_orch_harness,
            store_arc.clone(),
            pty.clone(),
            activity.clone(),
            runtime_dir.to_path_buf(),
            cwd,
        );

        let state = DaemonState {
            control_token: control_token.clone(),
            store: store_arc,
            schemas,
            pty: pty.clone(),
            activity,
            engine,
            orchestrator,
            runtime_dir: runtime_dir.to_path_buf(),
            started_at: now_rfc3339(),
            transport: Arc::new(Mutex::new(TransportStatus::default())),
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let pty_task =
            spawn_pty_socket_server(runtime_dir, control_token, pty, shutdown_rx.clone())?;

        let loop_state = state.clone();
        let cron_state = state.clone();
        let mut cron_shutdown_rx = shutdown_rx.clone();
        let sock_cleanup = sock_path.clone();
        let pid_cleanup = pid_path.clone();

        // Optional, configurable Cron Scheduler loop (Stage 7):
        // Strictly dormant when `cron_scheduler_enabled == false` (default).
        let cron_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cron_shutdown_rx.changed() => {
                        if *cron_shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        let enabled = { cron_state.store.lock().unwrap().cron_scheduler_enabled() };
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
                            }
                        }
                    }
                }
            }
        });

        let mut cap_shutdown = shutdown_rx.clone();
        let control_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        if let Ok((stream, _)) = accepted {
                            let st = loop_state.clone();
                            tokio::spawn(async move { handle_connection(stream, st).await });
                        }
                    }
                }
            }
            let _ = fs::remove_file(sock_cleanup);
            let _ = fs::remove_file(pid_cleanup);
        });

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        session::restore(data_dir, &state.pty, &cwd);
        let cap_pty = state.pty.clone();
        let cap_data = data_dir.to_path_buf();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cap_shutdown.changed() => {
                        if *cap_shutdown.borrow() {
                            session::capture(&cap_data, &cap_pty);
                            break;
                        }
                    }
                    _ = tick.tick() => session::capture(&cap_data, &cap_pty),
                }
            }
        });

        Ok(Self {
            state,
            shutdown_tx,
            control_task,
            pty_task,
            cron_task,
        })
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
        let _ = self.control_task.await;
        let _ = self.pty_task.await;
        let _ = self.cron_task.await;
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
        }
    }
}

/// Start the daemon and block until SIGINT/SIGTERM, then shut down cleanly.
pub async fn run_daemon_foreground(opts: StartOptions) -> Result<(), Box<dyn std::error::Error>> {
    // Validate port up-front BEFORE opening sockets when a network transport is enabled.
    let validated_port = match opts.transport {
        DaemonTransport::Tailcat | DaemonTransport::Ssh => {
            Some(validate_unprivileged_port(opts.port, current_process_is_root())?)
        }
        DaemonTransport::TuiOnly => None,
    };

    let data = opts.data_dir;
    let run = opts.runtime_dir;
    let daemon = RunningDaemon::start(&data, &run)?;
    if opts.load_examples {
        let loaded = daemon.register_starter_bundles();
        if !loaded.is_empty() {
            println!("loaded starter bundles: {}", loaded.join(", "));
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

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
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
            .get_bundle("lattice.hotwash", None)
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

async fn handle_connection(stream: UnixStream, state: DaemonState) {
    let peer_uid = match verify_same_user_peer(&stream) {
        Ok(uid) => uid,
        Err(_) => return,
    };

    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let mut role = ClientRole::Unauthenticated;

    while let Ok(Some(line)) = lines.next_line().await {
        if line.len() > MAX_JSONRPC_LINE_BYTES {
            let err = jsonrpc_err(Value::Null, ERR_PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", None);
            let _ = write_half.write_all(format!("{err}\n").as_bytes()).await;
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_err(Value::Null, ERR_PARSE, format!("Parse error: {e}"), None);
                let _ = write_half.write_all(format!("{err}\n").as_bytes()).await;
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = dispatch(&mut role, peer_uid, id, method, params, &state).await;
        if write_half
            .write_all(format!("{resp}\n").as_bytes())
            .await
            .is_err()
        {
            break;
        }
        let _ = write_half.flush().await;
    }
}

async fn dispatch(
    role: &mut ClientRole,
    peer_uid: u32,
    id: Value,
    method: &str,
    params: Value,
    state: &DaemonState,
) -> Value {
    match (&*role, method) {
        (ClientRole::Unauthenticated, "auth.hello") => {
            let req_role = params.get("role").and_then(|v| v.as_str()).unwrap_or("");
            match req_role {
                "tui" | "cli" => {
                    let tok = params
                        .get("control_token")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if tok == state.control_token {
                        *role = ClientRole::Control;
                        jsonrpc_ok(
                            id,
                            json!({
                                "authenticated": true,
                                "protocol_version": PROTOCOL_VERSION,
                                "role": req_role,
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
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            jsonrpc_ok(id, session::to_json(&session::load(&data)))
        }
        (ClientRole::Control, "session.workspace.open") => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            jsonrpc_ok(id, session::open_workspace(&data, &state.pty, name, cwd))
        }
        (ClientRole::Control, "session.workspace.rename") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::rename_workspace(&data, workspace_id, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.workspace.move") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let direction = params.get("direction").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::move_workspace(&data, workspace_id, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.workspace.close") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::close_workspace(&data, &state.pty, workspace_id) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.tab.open") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let program = params.get("program").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::open_tab(&data, &state.pty, workspace_id, name, program) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.tab.rename") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::rename_tab(&data, workspace_id, tab_id, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.tab.move") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let target_ws = params.get("target_workspace_id").and_then(|v| v.as_str());
            let direction = params.get("direction").and_then(|v| v.as_str());
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::move_tab(&data, workspace_id, tab_id, target_ws, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.tab.close") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::close_tab(&data, &state.pty, workspace_id, tab_id) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.pane.open") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = params.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
            let program = params.get("program").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::open_pane(&data, &state.pty, workspace_id, tab_id, cwd, program) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.list") => {
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            jsonrpc_ok(id, session::list_panes(&data, &state.pty))
        }
        (ClientRole::Control, "session.pane.get") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::get_pane(&data, &state.pty, target) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.read") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let lines = params
                .get("lines")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::read_pane(&data, &state.pty, target, lines) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.send_text") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let text = params.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let bracketed = params
                .get("bracketed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::send_text(&data, &state.pty, target, text, bracketed) {
                Ok(v) => jsonrpc_ok(id, v),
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
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::send_keys(&data, &state.pty, target, &keys) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.pane.run") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let command = params.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::run_command(&data, &state.pty, target, command) {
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
            let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
            let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(36) as u16;
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::resize_pane(&data, &state.pty, target, cols, rows) {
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
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::rename_pane(&data, target, name) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_INVALID_PARAMS, e, None),
            }
        }
        (ClientRole::Control, "session.pane.close") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::close_pane(&data, &state.pty, target) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_CONFLICT, e, None),
            }
        }
        (ClientRole::Control, "session.pane.respawn") => {
            let target = params
                .get("target")
                .or_else(|| params.get("seat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::respawn_pane(&data, &state.pty, target) {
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
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::move_pane(&data, target, target_ws, direction) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }
        (ClientRole::Control, "session.focus") => {
            let workspace_id = params.get("workspace_id").and_then(|v| v.as_str()).unwrap_or("");
            let tab_id = params.get("tab_id").and_then(|v| v.as_str());
            let pane_id = params.get("pane_id").and_then(|v| v.as_str());
            let data = { state.store.lock().unwrap().data_dir().to_path_buf() };
            match session::focus_pane(&data, workspace_id, tab_id, pane_id) {
                Ok(v) => jsonrpc_ok(id, v),
                Err(e) => jsonrpc_err(id, ERR_NOT_FOUND, e, None),
            }
        }

        // TUI / CLI Control RPCs
        (ClientRole::Control, "system.info") => {
            let (unacked, sem_mem, cron_en) = {
                let st = state.store.lock().unwrap();
                (
                    st.recover_unacked_outbox_count().unwrap_or(0),
                    st.semantic_memory_enabled(),
                    st.cron_scheduler_enabled(),
                )
            };
            let transport_json = state.transport.lock().unwrap().to_json();
            jsonrpc_ok(
                id,
                json!({
                    "daemon_version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "storage_schema_version": STORAGE_SCHEMA_VERSION,
                    "pid": std::process::id(),
                    "started_at": state.started_at,
                    "runtime_dir": state.runtime_dir.display().to_string(),
                    "pty_socket": state.runtime_dir.join("pty.sock").display().to_string(),
                    "transport": transport_json,
                    "unacked_outbox_messages": unacked,
                    "v1_adapters": ["codex", "opencode", "mock"],
                    "optional_modules": {
                        "semantic_memory": sem_mem,
                        "cron_scheduler": cron_en,
                        "remote_replication": false,
                        "otlp_export": false
                    }
                }),
            )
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
                Ok(s) => jsonrpc_ok(id, s),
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
            match res {
                Ok(profiles) => jsonrpc_ok(
                    id,
                    json!({ "harnesses": profiles, "endpoints": endpoints }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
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
        (ClientRole::Control, "settings.update") => {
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

            let mut patch = params.as_object().cloned().unwrap_or_default();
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
                    jsonrpc_ok(id, saved)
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

            let start_res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .start_bundle_run(&bid, ver, &inputs, parent_run, parent_step)
            };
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
        (ClientRole::Control | ClientRole::Adapter { .. }, "bundle.list") => {
            let limit = params.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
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
                Ok(cancelled_runs) => jsonrpc_ok(id, json!({ "cancelled_runs": cancelled_runs })),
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
            match state.engine.delete_run(run_id) {
                Ok(deleted_runs) => jsonrpc_ok(id, json!({ "deleted_runs": deleted_runs })),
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
        (ClientRole::Control, "seat.list") => {
            let Some(run_id) = params.get("run_id").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "missing params.run_id", None);
            };
            let res = { state.store.lock().unwrap().list_seats(run_id) };
            match res {
                Ok(seats) => jsonrpc_ok(id, json!({ "seats": seats })),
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
                let h = seat["current_harness"]
                    .as_str()
                    .map(String::from)
                    .or(role_harness)
                    .unwrap_or_else(|| "codex".to_string());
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
            let mut env_map = HashMap::from([("SHELL".to_string(), "/usr/bin/bash".to_string())]);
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
                    let cur_path = std::env::var("PATH").unwrap_or_default();
                    let new_path = if cur_path.is_empty() {
                        dir.display().to_string()
                    } else {
                        format!("{}:{cur_path}", dir.display())
                    };
                    env_map.insert("PATH".to_string(), new_path);
                }
            }
            for (k, v) in pty_cmd.env_set {
                env_map.insert(k, v);
            }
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
            let pty = state.pty.clone();
            let spec = PtySpawnSpec {
                seat_id: seat_id.to_string(),
                program,
                args,
                cwd,
                cols: 100,
                rows: 30,
                env: HashMap::new(),
                env_remove: Vec::new(),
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
            if name.contains('/') || name.contains('\\') || name.contains("..") {
                return jsonrpc_err(id, ERR_INVALID_PARAMS, "invalid artifact name", None);
            }
            let path = state
                .store
                .lock()
                .unwrap()
                .data_dir()
                .join("runs")
                .join(run_id)
                .join("artifacts")
                .join(name);
            match fs::read_to_string(&path) {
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

            // SEC-03: if candidate_yaml is attached, validate against forbidden permission mutations
            let mut guardrail_report: Option<Value> = None;
            if let (Some(bid), Some(cand_yaml)) = (bundle_id, candidate_yaml) {
                let base_doc = {
                    state
                        .store
                        .lock()
                        .unwrap()
                        .get_bundle(bid, None)
                        .ok()
                        .map(|(_yaml, def)| def)
                };
                if let Some(base) = base_doc {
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
            }

            let explicit_run_id = params
                .get("run_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let seat_id_opt = match &*role {
                ClientRole::Adapter { seat_id, .. } => Some(seat_id.clone()),
                _ => params.get("seat_id").and_then(|v| v.as_str()).map(String::from),
            };
            let resolved_run_id = explicit_run_id.or_else(|| {
                seat_id_opt
                    .as_deref()
                    .and_then(|s| s.split(':').next())
                    .filter(|s| s.starts_with("run_"))
                    .map(String::from)
            }).or_else(|| {
                state
                    .store
                    .lock()
                    .unwrap()
                    .list_runs(1)
                    .ok()
                    .and_then(|runs| runs.first().and_then(|r| r["run_id"].as_str().map(String::from)))
            });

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
            let scope = params.get("scope").and_then(|v| v.as_str());
            let scope_key = params.get("scope_key").and_then(|v| v.as_str());
            let kind = params
                .get("kind")
                .or_else(|| params.get("category"))
                .and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
            let (enabled, res) = {
                let st = state.store.lock().unwrap();
                (
                    st.semantic_memory_enabled(),
                    st.list_memories(scope, scope_key, kind, limit),
                )
            };
            match res {
                Ok(memories) => jsonrpc_ok(
                    id,
                    json!({ "enabled": enabled, "memories": memories }),
                ),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "memory.search") => {
            let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let scope = params.get("scope").and_then(|v| v.as_str());
            let scope_key = params.get("scope_key").and_then(|v| v.as_str());
            let kind = params
                .get("kind")
                .or_else(|| params.get("category"))
                .and_then(|v| v.as_str());
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
            let res = {
                state
                    .store
                    .lock()
                    .unwrap()
                    .search_memories(query, scope, scope_key, kind, None, limit)
            };
            match res {
                Ok(memories) => jsonrpc_ok(id, json!({ "memories": memories })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "memory.add") => {
            let input: MemoryInput = match serde_json::from_value(params.clone()) {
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
        (ClientRole::Control, "memory.prune") => {
            let res = { state.store.lock().unwrap().prune_expired_memories() };
            match res {
                Ok(pruned) => jsonrpc_ok(id, json!({ "pruned": pruned })),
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
            let sch = match state.store.lock().unwrap().get_schedule(schedule_id) {
                Ok(s) => s,
                Err(StorageError::NotFound(msg)) => return jsonrpc_err(id, ERR_NOT_FOUND, msg, None),
                Err(e) => return jsonrpc_err(id, -32603, e.to_string(), None),
            };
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
            let res = { state.store.lock().unwrap().list_traces(run_id, bundle_id) };
            match res {
                Ok(traces) => jsonrpc_ok(id, json!({ "traces": traces })),
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control | ClientRole::Adapter { .. }, "metrics.summary") => {
            let run_id = params.get("run_id").and_then(|v| v.as_str());
            let bundle_id = params.get("bundle_id").and_then(|v| v.as_str());
            let res = {
                let st = state.store.lock().unwrap();
                st.list_traces(run_id, bundle_id)
            };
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

                    for tr in &traces {
                        if tr["kind"].as_str() != Some("agent") {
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
                        let cached = attrs["cached_input_tokens"].as_u64().unwrap_or(0);
                        let tools = attrs["tool_calls"].as_u64().unwrap_or(0);

                        total_in = total_in.saturating_add(tin);
                        total_out = total_out.saturating_add(tout);
                        total_cached = total_cached.saturating_add(cached);
                        total_tools = total_tools.saturating_add(tools);
                        total_agent_latency_ms = total_agent_latency_ms.saturating_add(lat);
                        max_agent_latency_ms = max_agent_latency_ms.max(lat);
                        if let Some(c) = tr["cost_usd"].as_f64() {
                            total_cost += c;
                            any_cost = true;
                        }
                        if let Some(tb) = attrs["tool_breakdown"].as_object() {
                            for (k, v) in tb {
                                *tool_breakdown.entry(k.clone()).or_insert(0) +=
                                    v.as_u64().unwrap_or(0);
                            }
                        }

                        let bid = tr["bundle_id"].as_str().unwrap_or("unknown").to_string();
                        let entry = by_bundle.entry(bid.clone()).or_insert_with(|| {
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

                    let mut bundles_vec: Vec<Value> = by_bundle.into_values().collect();
                    bundles_vec.sort_by(|a, b| {
                        let ta = a["input_tokens"].as_u64().unwrap_or(0)
                            + a["output_tokens"].as_u64().unwrap_or(0);
                        let tb = b["input_tokens"].as_u64().unwrap_or(0)
                            + b["output_tokens"].as_u64().unwrap_or(0);
                        tb.cmp(&ta)
                    });

                    jsonrpc_ok(
                        id,
                        json!({
                            "totals": {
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
                                "cost_usd": if any_cost { json!(total_cost) } else { Value::Null },
                            },
                            "by_bundle": bundles_vec,
                            "spans": traces,
                        }),
                    )
                }
                Err(e) => jsonrpc_err(id, -32603, e.to_string(), None),
            }
        }
        (ClientRole::Control, "eval.run") => {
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
                state.store.lock().unwrap().append_transcript(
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
            let msg_id = params
                .get("message_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("msg_{}", Uuid::now_v7().simple()));
            let dest = params
                .get("destination_seat_id")
                .and_then(|v| v.as_str())
                .unwrap_or("$runtime");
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

        // 4. Register custom inference endpoint & named harness profile (`codex-ravix`), verify resolution & deletion guards
        let ep = cli
            .call(
                "endpoint.upsert",
                json!({
                    "id": "ravix",
                    "label": "Ravix Gateway",
                    "base_url": "https://ravix.local/v1",
                    "wire_api": "responses",
                    "api_key_env": "RAVIX_API_KEY",
                    "provider_name": "ravix"
                }),
            )
            .await
            .unwrap();
        assert_eq!(ep["result"]["id"], "ravix");

        let hp = cli
            .call(
                "harness.upsert",
                json!({
                    "name": "codex-ravix",
                    "provider": "codex",
                    "auth_mode": "endpoint",
                    "endpoint_id": "ravix",
                    "model": "gpt-6.2-astra",
                    "native_profile": "ravix"
                }),
            )
            .await
            .unwrap();
        assert_eq!(hp["result"]["name"], "codex-ravix");

        // Deleting endpoint while referenced by harness profile returns CONFLICT
        let ep_conflict = cli
            .call("endpoint.delete", json!({ "id": "ravix" }))
            .await
            .unwrap();
        assert!(ep_conflict.get("error").is_some());

        // Verify build_interactive_pty_command emits both `-p ravix` and inline `-c model_provider="ravix"`
        let resolved = daemon.state.store.lock().unwrap().resolve_harness("codex-ravix").unwrap();
        let pty_cmd = build_interactive_pty_command(&resolved, std::path::Path::new("."), None, None, true, None).unwrap();
        assert_eq!(pty_cmd.program, "codex");
        assert!(pty_cmd.args.contains(&"-p".to_string()));
        assert!(pty_cmd.args.iter().any(|a| a.contains("model_provider=\"ravix\"")));
        assert!(pty_cmd.args.iter().any(|a| a.contains("env_key=\"RAVIX_API_KEY\"")));

        // Subscription profile scrubs OPENAI_BASE_URL cleanly
        let sub = daemon.state.store.lock().unwrap().resolve_harness("codex").unwrap();
        let sub_cmd = build_interactive_pty_command(&sub, std::path::Path::new("."), None, None, true, None).unwrap();
        assert!(sub_cmd.env_remove.contains(&"OPENAI_BASE_URL".to_string()));

        let del_hp = cli
            .call("harness.delete", json!({ "name": "codex-ravix" }))
            .await
            .unwrap();
        assert_eq!(del_hp["result"]["deleted"], true);
        let del_ep = cli
            .call("endpoint.delete", json!({ "id": "ravix" }))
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
}
