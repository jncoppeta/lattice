use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use lattice_core::utc::UtcDateTime;
use lattice_adapters::{
    ActivityTracker, AdapterInvocation, AdapterOutcome, RecentTurn, build_interactive_pty_command,
    build_swap_handoff_packet, inspect_worktree, run_adapter_turn,
};
use lattice_core::domain::{
    BundleGraphSnapshot, DeliveryStatus, DurableMessage, FidelityTier, MessageType, Part,
    resolve_harness_profile,
};
use lattice_core::validate::SchemaRegistry;
use lattice_pty::{PtyManager, PtySpawnSpec};
use lattice_storage::{MemoryInput, MemoryStore, Storage, StorageError};
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::sync::{broadcast, oneshot, watch};
use uuid::Uuid;

use crate::worktree::{inspect_change_ref, provision_worktree};

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("runtime error: {0}")]
    Execution(String),
}

/// Live, currently-active Bundle Seat tracked in lock-free memory for sub-millisecond
/// discovery (`list_teammates` / `msg.peers`), bidirectional `Pane <-> Seat` routing (`msg.send`),
/// and immediate unreferencing on task completion or run termination.
#[derive(Debug, Clone)]
pub struct ActiveBundleSeat {
    pub seat_id: String,
    pub run_id: String,
    pub role: String,
    pub harness: String,
    pub status: String,
    pub worktree_path: Option<String>,
    pub started_at_ms: i64,
    pub parent_seat: Option<String>,
}

/// Request to spawn a headless background Seat Agent on behalf of a Controller Pane
/// (or another controller agent), giving pane agents the same background worker capability
/// as the Orchestrator without opening visible terminal tabs.
#[derive(Debug, Clone)]
pub struct ControllerSeatRequest {
    pub role: String,
    pub prompt: String,
    pub parent_seat: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub cwd: Option<String>,
    pub workspace_mode: String,
    pub timeout_secs: u64,
    pub wait: bool,
    pub notify_parent: bool,
}

/// Persisted-in-memory status & outcome record for a controller-spawned Seat Agent.
/// Remains queryable via `seat.status` / `seat.wait` / `seat.read` even after the seat's
/// background process has been immediately shut down & unreferenced from active seats.
#[derive(Debug, Clone)]
pub struct ControllerSeatRecord {
    pub seat_id: String,
    pub run_id: String,
    pub role: String,
    pub parent_seat: Option<String>,
    pub harness: String,
    pub model: Option<String>,
    pub cwd: String,
    pub workspace_mode: String,
    pub worktree_path: Option<String>,
    pub status: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub latency_ms: Option<u64>,
    pub result_text: Option<String>,
    pub error: Option<String>,
    pub notify_parent: bool,
}

impl ControllerSeatRecord {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "completed" | "failed" | "cancelled" | "timed_out"
        )
    }

    pub fn to_json(&self, pty_alive: bool, active: bool) -> Value {
        let elapsed_ms = self
            .finished_at_ms
            .unwrap_or_else(now_epoch_ms)
            .saturating_sub(self.started_at_ms)
            .max(0);
        json!({
            "kind": "seat",
            "seat_id": self.seat_id,
            "run_id": self.run_id,
            "role": self.role,
            "parent_seat": self.parent_seat,
            "harness": self.harness,
            "current_harness": self.harness,
            "model": self.model,
            "cwd": self.cwd,
            "workspace_mode": self.workspace_mode,
            "worktree_path": self.worktree_path,
            "status": self.status,
            "active": active,
            "pty_alive": pty_alive,
            "started_at_ms": self.started_at_ms,
            "finished_at_ms": self.finished_at_ms,
            "elapsed_ms": elapsed_ms,
            "latency_ms": self.latency_ms,
            "result": self.result_text,
            "error": self.error,
        })
    }
}

impl ActiveBundleSeat {
    /// Returns the unique per-run seat key (e.g. `coder-backend`, `coder-tui`, `coordinator`,
    /// `investigator`), falling back to `role` if no `:` delimiter is present.
    pub fn seat_key(&self) -> &str {
        self.seat_id
            .split_once(':')
            .map(|(_, k)| k)
            .filter(|k| !k.is_empty())
            .unwrap_or(&self.role)
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn build_seat_mcp_url(runtime_dir: Option<&Path>, seat_id: &str) -> Option<String> {
    let rt = runtime_dir?;
    let raw = fs::read_to_string(rt.join("mcp.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let url = v["url"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    let sep = if url.contains('?') { '&' } else { '?' };
    Some(format!("{url}{sep}mode=orchestrator&seat={seat_id}"))
}

#[derive(Clone)]
pub struct ExecutionEngine {
    pub store: Arc<Mutex<Storage>>,
    pub schemas: Arc<SchemaRegistry>,
    pub pty: PtyManager,
    pub activity: ActivityTracker,
    pub runtime_dir: Option<PathBuf>,
    pub events: broadcast::Sender<Value>,
    active_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    escalation_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>,
    interactive_waiters: Arc<Mutex<HashMap<(String, String), oneshot::Sender<Option<String>>>>>,
    run_overrides: Arc<Mutex<HashMap<String, Option<String>>>>,
    active_seats: Arc<RwLock<HashMap<String, ActiveBundleSeat>>>,
    controller_seats: Arc<RwLock<HashMap<String, ControllerSeatRecord>>>,
    controller_seat_notify: Arc<tokio::sync::Notify>,
}

impl ExecutionEngine {
    pub fn new(
        store: Arc<Mutex<Storage>>,
        schemas: Arc<SchemaRegistry>,
        pty: PtyManager,
    ) -> Self {
        Self::with_activity(store, schemas, pty, ActivityTracker::new())
    }

    pub fn with_activity(
        store: Arc<Mutex<Storage>>,
        schemas: Arc<SchemaRegistry>,
        pty: PtyManager,
        activity: ActivityTracker,
    ) -> Self {
        let (events, _) = broadcast::channel(512);
        Self {
            store,
            schemas,
            pty,
            activity,
            runtime_dir: None,
            events,
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            escalation_waiters: Arc::new(Mutex::new(HashMap::new())),
            interactive_waiters: Arc::new(Mutex::new(HashMap::new())),
            run_overrides: Arc::new(Mutex::new(HashMap::new())),
            active_seats: Arc::new(RwLock::new(HashMap::new())),
            controller_seats: Arc::new(RwLock::new(HashMap::new())),
            controller_seat_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Registers or refreshes a live active Bundle Seat in the lock-free registry.
    pub fn register_active_seat(
        &self,
        run_id: &str,
        seat_id: &str,
        role: &str,
        harness: &str,
        status: &str,
        worktree_path: Option<String>,
    ) {
        self.register_active_seat_with_parent(
            run_id,
            seat_id,
            role,
            harness,
            status,
            worktree_path,
            None,
        );
    }

    pub fn register_active_seat_with_parent(
        &self,
        run_id: &str,
        seat_id: &str,
        role: &str,
        harness: &str,
        status: &str,
        worktree_path: Option<String>,
        parent_seat: Option<String>,
    ) {
        if let Ok(mut map) = self.active_seats.write() {
            map.insert(
                seat_id.to_string(),
                ActiveBundleSeat {
                    seat_id: seat_id.to_string(),
                    run_id: run_id.to_string(),
                    role: role.to_string(),
                    harness: harness.to_string(),
                    status: status.to_string(),
                    worktree_path,
                    started_at_ms: now_epoch_ms(),
                    parent_seat,
                },
            );
        }
    }

    /// Immediately shuts down a Bundle Seat once its task finishes (or fails/cancels):
    /// kills any live PTY / virtual screen, clears live activity, unreferences it from the
    /// active seat registry, persists its terminal status in storage, and emits `event.seat.shutdown`.
    pub fn shutdown_seat(&self, run_id: &str, seat_id: &str, terminal_status: &str) {
        self.pty.kill(seat_id);
        self.activity.clear_seat(seat_id);
        if let Ok(mut map) = self.active_seats.write() {
            map.remove(seat_id);
        }
        {
            if let Ok(mut st) = self.store.lock() {
                let _ = st.update_seat_state(seat_id, terminal_status, None, None);
            }
        }
        self.emit_event(
            "event.seat.shutdown",
            json!({
                "run_id": run_id,
                "seat_id": seat_id,
                "status": terminal_status,
            }),
        );
    }

    /// Lock-free snapshot of all currently active/live Bundle Seats (never includes shut-down or expired seats).
    pub fn active_seats_snapshot(&self) -> Vec<ActiveBundleSeat> {
        self.active_seats
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns `true` if `seat_id` is currently tracked as an active Bundle Seat.
    pub fn is_seat_active(&self, seat_id: &str) -> bool {
        self.active_seats
            .read()
            .map(|m| m.contains_key(seat_id))
            .unwrap_or(false)
    }

    /// Resolves a target string (`run_<id>:<role>`, short role name like `investigator` / `coordinator`,
    /// or `seat_id` suffix) to a live active Bundle Seat in O(N_active) with zero storage locks.
    /// When `caller_seat` belongs to a Bundle Run (`run_<id>:...`), prefers a matching role in the SAME run.
    pub fn resolve_active_seat(
        &self,
        target: &str,
        caller_seat: Option<&str>,
    ) -> Option<ActiveBundleSeat> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return None;
        }
        let guard = self.active_seats.read().ok()?;
        // 1. Exact seat_id match (case-insensitive)
        if let Some(exact) = guard.get(trimmed) {
            return Some(exact.clone());
        }
        if let Some(ci) = guard
            .values()
            .find(|s| s.seat_id.eq_ignore_ascii_case(trimmed))
        {
            return Some(ci.clone());
        }
        // 2. Same-run exact seat-key suffix preference (e.g. `coder-backend` vs `coder-tui`), then role
        let caller_run = caller_seat
            .and_then(|cs| cs.split_once(':'))
            .filter(|(prefix, _)| prefix.starts_with("run_") || prefix.starts_with("ctrl_"))
            .map(|(prefix, _)| prefix);
        if let Some(crun) = caller_run {
            let full_candidate = format!("{crun}:{trimmed}");
            if let Some(same_run) = guard.values().find(|s| {
                s.run_id == crun
                    && (s.seat_id.eq_ignore_ascii_case(&full_candidate)
                        || s.seat_key().eq_ignore_ascii_case(trimmed))
            }) {
                return Some(same_run.clone());
            }
            let mut same_run_role: Vec<&ActiveBundleSeat> = guard
                .values()
                .filter(|s| s.run_id == crun && s.role.eq_ignore_ascii_case(trimmed))
                .collect();
            same_run_role.sort_by(|a, b| a.seat_id.cmp(&b.seat_id));
            if let Some(hit) = same_run_role.first() {
                return Some((*hit).clone());
            }
        }
        // 3. Exact seat-key suffix match across active runs (unambiguous for parallel seats like `coder-backend`)
        let mut key_matches: Vec<&ActiveBundleSeat> = guard
            .values()
            .filter(|s| s.seat_key().eq_ignore_ascii_case(trimmed))
            .collect();
        key_matches.sort_by(|a, b| {
            b.started_at_ms
                .cmp(&a.started_at_ms)
                .then_with(|| a.seat_id.cmp(&b.seat_id))
        });
        if let Some(hit) = key_matches.first() {
            return Some((*hit).clone());
        }
        // 4. Broad role fallback (deterministic sort by seat_id so repeated sends never flip targets)
        let mut role_matches: Vec<&ActiveBundleSeat> = guard
            .values()
            .filter(|s| s.role.eq_ignore_ascii_case(trimmed))
            .collect();
        role_matches.sort_by(|a, b| a.seat_id.cmp(&b.seat_id));
        role_matches.first().copied().cloned()
    }

    pub fn with_runtime_dir(mut self, runtime_dir: PathBuf) -> Self {
        self.runtime_dir = Some(runtime_dir);
        self
    }

    /// Spawn a headless, task-scoped background Seat Agent on behalf of a Controller Pane
    /// (giving pane agents the same background worker capability as the Orchestrator).
    /// Automatically shuts down and unreferences the seat immediately on completion/failure/timeout.
    pub async fn spawn_controller_seat(
        &self,
        req: ControllerSeatRequest,
        on_complete: Option<Arc<dyn Fn(ControllerSeatRecord) + Send + Sync>>,
    ) -> Result<Value, RuntimeError> {
        let prompt = req.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(RuntimeError::Execution(
                "seat.spawn requires a non-empty `prompt` describing the seat agent's task"
                    .to_string(),
            ));
        }

        let role_raw = req.role.trim();
        let role_slug: String = if role_raw.is_empty() {
            "worker".to_string()
        } else {
            role_raw
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .trim_matches('-')
                .chars()
                .take(32)
                .collect()
        };
        let role = if role_slug.is_empty() {
            "worker".to_string()
        } else {
            role_slug
        };

        let harness = req
            .harness
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(lattice_adapters::default_installed_orchestrator_harness);

        // Use random UUIDv4 hex (12 chars = 48 bits) — NEVER UUIDv7 prefix `[..8]`, which only
        // increments once every 65.5s and caused concurrent seat spawns to collide on `run_id`
        // and mutually cancel each other via `active_cancels`!
        let short_id = &Uuid::new_v4().simple().to_string()[..12];
        let run_id = format!("ctrl_{short_id}");
        let seat_id = format!("{run_id}:{role}");
        let seat_token = format!("st_{}", Uuid::new_v4().simple());

        let base_cwd = req
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let workspace_mode = match req.workspace_mode.trim().to_ascii_lowercase().as_str() {
            "isolated_worktree" | "worktree" => "isolated_worktree".to_string(),
            "read_only" | "shared_read_only" => "shared_read_only".to_string(),
            _ => "shared".to_string(),
        };

        // Optional isolated git worktree when requested inside a git repo
        let mut effective_cwd = base_cwd.clone();
        let mut worktree_path_opt: Option<String> = None;
        if workspace_mode == "isolated_worktree" {
            let data_dir = { self.store.lock().unwrap().data_dir().to_path_buf() };
            let wt_dir = data_dir.join("runs").join(&run_id).join("worktrees").join(&role);
            let branch = format!("lattice/ctrl_{short_id}_{role}");
            if let Some(parent) = wt_dir.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let out = std::process::Command::new("git")
                .args(["worktree", "add", "-b", &branch])
                .arg(&wt_dir)
                .arg("HEAD")
                .current_dir(&base_cwd)
                .output();
            if let Ok(o) = out
                && o.status.success()
                && wt_dir.exists()
            {
                worktree_path_opt = Some(wt_dir.display().to_string());
                effective_cwd = wt_dir;
            }
        }

        let cwd_str = effective_cwd.display().to_string();
        let started_at_ms = now_epoch_ms();
        let rec = ControllerSeatRecord {
            seat_id: seat_id.clone(),
            run_id: run_id.clone(),
            role: role.clone(),
            parent_seat: req.parent_seat.clone(),
            harness: harness.clone(),
            model: req.model.clone(),
            cwd: cwd_str.clone(),
            workspace_mode: workspace_mode.clone(),
            worktree_path: worktree_path_opt.clone(),
            status: "running".to_string(),
            started_at_ms,
            finished_at_ms: None,
            latency_ms: None,
            result_text: None,
            error: None,
            notify_parent: req.notify_parent,
        };
        if let Ok(mut map) = self.controller_seats.write() {
            map.insert(seat_id.clone(), rec.clone());
        }

        self.register_active_seat_with_parent(
            &run_id,
            &seat_id,
            &role,
            &harness,
            "running",
            Some(cwd_str.clone()),
            req.parent_seat.clone(),
        );

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.active_cancels
            .lock()
            .unwrap()
            .insert(seat_id.clone(), cancel_tx);

        let mut extra_env = HashMap::new();
        extra_env.insert("LATTICE_RUN_ID".to_string(), run_id.clone());
        extra_env.insert("LATTICE_SEAT_ID".to_string(), seat_id.clone());
        extra_env.insert("LATTICE_SEAT_TOKEN".to_string(), seat_token.clone());
        if let Some(ref ps) = req.parent_seat {
            extra_env.insert("LATTICE_PARENT_SEAT".to_string(), ps.clone());
        }
        if let Some(ref rt) = self.runtime_dir {
            extra_env.insert("LATTICE_RUNTIME_DIR".to_string(), rt.display().to_string());
        }
        if let Some(mcp_url) = build_seat_mcp_url(self.runtime_dir.as_deref(), &seat_id) {
            extra_env.insert("LATTICE_MCP_URL".to_string(), mcp_url);
        }

        let parent_hint = req
            .parent_seat
            .as_deref()
            .map(|p| format!("Controller parent seat: `{p}`. You can message your controller or teammates directly via Lattice MCP (`send_message` / `check_inbox` / `list_teammates`).\n"))
            .unwrap_or_default();
        let full_prompt = format!(
            "[Lattice Background Seat Agent: role=`{role}`, seat_id=`{seat_id}`]\n\
             {parent_hint}\
             Complete the task below concisely and return a clear, evidence-backed final answer (your process auto-shuts down cleanly once you finish).\n\n\
             {prompt}"
        );

        let timeout_secs = req.timeout_secs.clamp(5, 3600);
        let mut inv = AdapterInvocation {
            run_id: run_id.clone(),
            step_id: format!("ctrl.{role}"),
            role: role.clone(),
            seat_id: seat_id.clone(),
            instance_id: String::new(),
            harness: harness.clone(),
            model: req.model.clone(),
            reasoning_effort: req.reasoning_effort.clone(),
            prompt: full_prompt,
            cwd: effective_cwd,
            artifacts_dir: PathBuf::new(),
            workspace_mode: workspace_mode.clone(),
            resume_session_id: None,
            previous_cumulative_tokens: None,
            attempt_index: 1,
            extra_env,
            is_orchestrator: false,
            activity: Some(self.activity.clone()),
            resolved_harness: None,
            sandbox: None,
        };

        let eng = self.clone();
        let seat_id_bg = seat_id.clone();
        let run_id_bg = run_id.clone();
        let role_bg = role.clone();
        let harness_bg = harness.clone();
        let cwd_bg = cwd_str.clone();
        let seat_token_bg = seat_token.clone();
        let wait_sync = req.wait;

        tokio::spawn(async move {
            // Perform Fjall registration & artifacts dir creation off the RPC hot path so
            // `seat.spawn` stays sub-millisecond (<1ms p99) even during Fjall WAL sync/compaction!
            let store_for_init = eng.store.clone();
            let run_id_init = run_id_bg.clone();
            let seat_id_init = seat_id_bg.clone();
            let role_init = role_bg.clone();
            let harness_init = harness_bg.clone();
            let cwd_init = cwd_bg.clone();
            let token_init = seat_token_bg.clone();
            let (artifacts_dir, resolved_harness, instance_id_bg) =
                tokio::task::spawn_blocking(move || {
                    let mut st = store_for_init.lock().unwrap();
                    let artifacts_dir = st.data_dir().join("runs").join(&run_id_init).join("artifacts");
                    let _ = fs::create_dir_all(&artifacts_dir);
                    let resolved = st.resolve_harness(&harness_init).ok();
                    let _ = st.ensure_delegate_seat(
                        &run_id_init,
                        &seat_id_init,
                        &role_init,
                        &harness_init,
                        Some(&cwd_init),
                    );
                    let inst_id = st
                        .register_agent_instance(&seat_id_init, &harness_init, &token_init)
                        .unwrap_or_else(|_| format!("inst_{}", Uuid::now_v7().simple()));
                    (artifacts_dir, resolved, inst_id)
                })
                .await
                .unwrap_or_else(|_| {
                    (
                        PathBuf::from("/tmp"),
                        None,
                        format!("inst_{}", Uuid::now_v7().simple()),
                    )
                });
            inv.artifacts_dir = artifacts_dir;
            inv.resolved_harness = resolved_harness;
            inv.instance_id = instance_id_bg.clone();

            let wait_explicit_cancel = async {
                loop {
                    if *cancel_rx.borrow() {
                        break;
                    }
                    if cancel_rx.changed().await.is_err() {
                        // Sender dropped without explicit `true` (e.g. cleanup); only cancel if true.
                        if *cancel_rx.borrow() {
                            break;
                        }
                        std::future::pending::<()>().await;
                    }
                }
            };
            let turn_outcome = tokio::select! {
                res = run_adapter_turn(&inv, &eng.pty) => Ok(res),
                _ = wait_explicit_cancel => Err("cancelled"),
                _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => Err("timed_out"),
            };

            let (terminal_status, result_text, err_msg, latency_ms, native_sid) = match turn_outcome
            {
                Ok(Ok(turn)) => (
                    "completed".to_string(),
                    Some(turn.assistant_text),
                    None,
                    Some(turn.metrics.latency_ms),
                    turn.native_session_id,
                ),
                Ok(Err(e)) => (
                    "failed".to_string(),
                    None,
                    Some(e.to_string()),
                    None,
                    None,
                ),
                Err("cancelled") => (
                    "cancelled".to_string(),
                    None,
                    Some("stopped by controller".to_string()),
                    None,
                    None,
                ),
                Err(_) => (
                    "timed_out".to_string(),
                    None,
                    Some(format!("seat timed out after {timeout_secs}s")),
                    None,
                    None,
                ),
            };

            {
                let mut st = eng.store.lock().unwrap();
                let inst_state = if terminal_status == "completed" {
                    "exited"
                } else {
                    "crashed"
                };
                let _ = st.update_instance_session(
                    &instance_id_bg,
                    native_sid.as_deref(),
                    inst_state,
                );
                let transcript_body = result_text
                    .as_deref()
                    .or(err_msg.as_deref())
                    .unwrap_or("");
                let _ = st.append_transcript(
                    &run_id_bg,
                    &seat_id_bg,
                    Some(&instance_id_bg),
                    "assistant",
                    transcript_body,
                    &json!({
                        "record_kind": "controller_seat_result",
                        "role": role_bg,
                        "status": terminal_status,
                        "latency_ms": latency_ms,
                    }),
                );
            }

            // Immediately shut down background process & unreference from active_seats!
            eng.shutdown_seat(&run_id_bg, &seat_id_bg, &terminal_status);
            eng.active_cancels.lock().unwrap().remove(&seat_id_bg);

            let finished_at_ms = now_epoch_ms();
            let final_rec = {
                let mut map = eng.controller_seats.write().unwrap();
                if let Some(entry) = map.get_mut(&seat_id_bg) {
                    entry.status = terminal_status.clone();
                    entry.finished_at_ms = Some(finished_at_ms);
                    entry.latency_ms = latency_ms.or_else(|| {
                        Some(finished_at_ms.saturating_sub(entry.started_at_ms).max(0) as u64)
                    });
                    entry.result_text = result_text;
                    entry.error = err_msg;
                }
                let snap = map.get(&seat_id_bg).cloned();
                // Keep completed seat history bounded to 256 entries
                if map.len() > 256 {
                    let mut terminal_keys: Vec<(i64, String)> = map
                        .values()
                        .filter(|r| r.is_terminal())
                        .map(|r| (r.finished_at_ms.unwrap_or(r.started_at_ms), r.seat_id.clone()))
                        .collect();
                    terminal_keys.sort_by_key(|(ts, _)| *ts);
                    let drop_n = map.len().saturating_sub(256);
                    for (_, k) in terminal_keys.into_iter().take(drop_n) {
                        map.remove(&k);
                    }
                }
                snap
            };

            eng.controller_seat_notify.notify_waiters();
            if let (Some(cb), Some(r)) = (on_complete, final_rec) {
                cb(r);
            }
        });

        if wait_sync {
            let waited = self
                .wait_controller_seats(&[seat_id.clone()], timeout_secs.saturating_mul(1000) + 2000, true)
                .await;
            if let Some(first) = waited["seats"].as_array().and_then(|a| a.first()) {
                return Ok(json!({
                    "ok": first["status"].as_str() == Some("completed"),
                    "waited": true,
                    "seat": first,
                    "seat_id": seat_id,
                    "run_id": run_id,
                    "role": role,
                    "status": first["status"],
                    "result": first["result"],
                    "error": first["error"],
                    "elapsed_ms": first["elapsed_ms"],
                }));
            }
        }

        Ok(json!({
            "ok": true,
            "kind": "seat",
            "seat_id": seat_id,
            "run_id": run_id,
            "role": role,
            "parent_seat": req.parent_seat,
            "harness": harness,
            "model": req.model,
            "cwd": cwd_str,
            "workspace_mode": workspace_mode,
            "worktree_path": worktree_path_opt,
            "status": "running",
            "message_target": seat_id,
            "notify_parent": req.notify_parent,
            "note": "Background seat agent spawned. It will auto-shutdown on completion and send its result to your inbox (or use seat_wait / seat_status / seat_read / seat_stop).",
        }))
    }

    /// Resolve a controller seat ID by exact `seat_id`, `run_id`, or unique role suffix.
    fn resolve_controller_seat_id(&self, query: &str) -> Option<String> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let map = self.controller_seats.read().ok()?;
        if map.contains_key(q) {
            return Some(q.to_string());
        }
        if let Some(r) = map.values().find(|r| r.seat_id.eq_ignore_ascii_case(q) || r.run_id.eq_ignore_ascii_case(q)) {
            return Some(r.seat_id.clone());
        }
        let mut by_role: Vec<&ControllerSeatRecord> = map
            .values()
            .filter(|r| r.role.eq_ignore_ascii_case(q))
            .collect();
        by_role.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms));
        by_role.first().map(|r| r.seat_id.clone())
    }

    pub fn stop_controller_seat(&self, seat_query: &str, reason: &str) -> Result<Value, RuntimeError> {
        let sid = self
            .resolve_controller_seat_id(seat_query)
            .or_else(|| {
                self.resolve_active_seat(seat_query, None)
                    .map(|s| s.seat_id)
            })
            .ok_or_else(|| RuntimeError::Execution(format!("seat '{seat_query}' not found")))?;

        let run_id = sid
            .split_once(':')
            .map(|(r, _)| r.to_string())
            .unwrap_or_else(|| sid.clone());

        let cancel_tx = {
            let mut map = self.active_cancels.lock().unwrap();
            map.remove(&sid).or_else(|| map.remove(&run_id))
        };
        if let Some(tx) = cancel_tx {
            let _ = tx.send(true);
        }
        self.shutdown_seat(&run_id, &sid, "cancelled");

        let mut prev_status = "running".to_string();
        if let Ok(mut map) = self.controller_seats.write()
            && let Some(rec) = map.get_mut(&sid)
        {
            prev_status = rec.status.clone();
            if !rec.is_terminal() {
                rec.status = "cancelled".to_string();
                rec.finished_at_ms = Some(now_epoch_ms());
                rec.error = Some(if reason.trim().is_empty() {
                    "stopped by controller".to_string()
                } else {
                    reason.trim().to_string()
                });
            }
        }
        self.controller_seat_notify.notify_waiters();

        Ok(json!({
            "ok": true,
            "seat_id": sid,
            "run_id": run_id,
            "previous_status": prev_status,
            "status": "cancelled",
            "pty_alive": false,
            "active": false,
        }))
    }

    pub fn get_controller_seat_status(&self, seat_query: &str) -> Option<Value> {
        let sid = self.resolve_controller_seat_id(seat_query)?;
        let rec = self.controller_seats.read().ok()?.get(&sid)?.clone();
        let pty_alive = self.pty.is_alive(&sid);
        let active = self.is_seat_active(&sid);
        let mut val = rec.to_json(pty_alive, active);
        if active
            && let Ok((snap, _)) = self.pty.snapshot(&sid)
        {
            let tail: Vec<String> = snap
                .grid
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|c| c.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .filter(|l| !l.is_empty())
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if let Some(obj) = val.as_object_mut() {
                obj.insert("live_tail".to_string(), json!(tail));
            }
        }
        Some(val)
    }

    pub fn list_controller_seats(&self, parent_seat: Option<&str>, include_inactive: bool) -> Vec<Value> {
        let Ok(map) = self.controller_seats.read() else {
            return Vec::new();
        };
        let mut items: Vec<&ControllerSeatRecord> = map
            .values()
            .filter(|r| {
                if let Some(ps) = parent_seat
                    && !ps.trim().is_empty()
                    && !r
                        .parent_seat
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case(ps.trim()))
                {
                    return false;
                }
                include_inactive || !r.is_terminal()
            })
            .collect();
        items.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms));
        items
            .into_iter()
            .map(|r| {
                r.to_json(
                    self.pty.is_alive(&r.seat_id),
                    self.is_seat_active(&r.seat_id),
                )
            })
            .collect()
    }

    pub async fn wait_controller_seats(
        &self,
        seat_queries: &[String],
        timeout_ms: u64,
        wait_all: bool,
    ) -> Value {
        let resolved: Vec<String> = seat_queries
            .iter()
            .map(|q| self.resolve_controller_seat_id(q).unwrap_or_else(|| q.clone()))
            .collect();
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.clamp(50, 3_600_000));
        let mut timed_out = false;

        loop {
            let mut snapshots = Vec::with_capacity(resolved.len());
            let mut done_count = 0usize;
            {
                let map = self.controller_seats.read().unwrap();
                for sid in &resolved {
                    if let Some(rec) = map.get(sid) {
                        if rec.is_terminal() {
                            done_count += 1;
                        }
                        snapshots.push(rec.to_json(
                            self.pty.is_alive(sid),
                            self.is_seat_active(sid),
                        ));
                    } else {
                        done_count += 1;
                        snapshots.push(json!({
                            "seat_id": sid,
                            "status": "not_found",
                            "active": false,
                            "pty_alive": false,
                        }));
                    }
                }
            }
            let satisfied = if resolved.is_empty() {
                true
            } else if wait_all {
                done_count == resolved.len()
            } else {
                done_count > 0
            };
            if satisfied || timed_out {
                return json!({
                    "ok": !timed_out,
                    "timed_out": timed_out,
                    "completed_count": done_count,
                    "total": resolved.len(),
                    "seats": snapshots,
                });
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                timed_out = true;
                continue;
            }
            let remaining = deadline.saturating_duration_since(now);
            let _ = tokio::time::timeout(remaining, self.controller_seat_notify.notified()).await;
            if tokio::time::Instant::now() >= deadline {
                timed_out = true;
            }
        }
    }

    pub fn read_controller_seat(&self, seat_query: &str, lines: usize) -> Result<Value, RuntimeError> {
        let sid = self
            .resolve_controller_seat_id(seat_query)
            .or_else(|| {
                self.resolve_active_seat(seat_query, None)
                    .map(|s| s.seat_id)
            })
            .unwrap_or_else(|| seat_query.trim().to_string());

        let max_lines = lines.clamp(1, 2000);
        let active = self.is_seat_active(&sid);
        let pty_alive = self.pty.is_alive(&sid);

        let mut live_lines: Vec<String> = Vec::new();
        if pty_alive
            && let Ok((snap, _)) = self.pty.snapshot(&sid)
        {
            let all: Vec<String> = snap
                .grid
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|c| c.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect();
            let start = all.len().saturating_sub(max_lines);
            live_lines = all[start..].to_vec();
        }

        let ctrl_rec = self
            .controller_seats
            .read()
            .ok()
            .and_then(|m| m.get(&sid).cloned());
        let transcripts = self
            .store
            .lock()
            .unwrap()
            .list_seat_transcripts(&sid)
            .unwrap_or_default();

        if ctrl_rec.is_none() && !pty_alive && transcripts.is_empty() {
            return Err(RuntimeError::Execution(format!("seat '{seat_query}' not found")));
        }

        let status = ctrl_rec
            .as_ref()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| if active { "running".to_string() } else { "completed".to_string() });
        let result_text = ctrl_rec
            .as_ref()
            .and_then(|r| r.result_text.clone())
            .or_else(|| {
                transcripts
                    .last()
                    .and_then(|t| t["content"].as_str().map(String::from))
            });

        Ok(json!({
            "ok": true,
            "kind": "seat",
            "seat_id": sid,
            "status": status,
            "active": active,
            "pty_alive": pty_alive,
            "role": ctrl_rec.as_ref().map(|r| r.role.as_str()),
            "parent_seat": ctrl_rec.as_ref().and_then(|r| r.parent_seat.as_deref()),
            "harness": ctrl_rec.as_ref().map(|r| r.harness.as_str()),
            "result": result_text,
            "error": ctrl_rec.as_ref().and_then(|r| r.error.as_deref()),
            "live_lines": live_lines,
            "transcript_count": transcripts.len(),
            "transcripts": transcripts,
        }))
    }

    /// Builds a complete, self-contained context brief for a Bundle Coordinator Seat (`{run_id}:coordinator`),
    /// including the original user request/inputs, step statuses, escalation policy, persisted artifacts,
    /// and (when finished) inline previews of key output artifacts so the Coordinator always knows full context.
    pub fn build_coordinator_brief(&self, run_id: &str) -> String {
        let (bundle_id, bundle_name, status, inputs, policy_instr, bubble, steps, artifacts, artifacts_dir) = {
            let st = self.store.lock().unwrap();
            let summary = st.get_run_summary(run_id).unwrap_or_else(|_| json!({}));
            let bid = summary["bundle_id"].as_str().unwrap_or("unknown").to_string();
            let ver = summary["bundle_version"].as_str();
            let status = summary["status"].as_str().unwrap_or("running").to_string();
            let inputs = summary["inputs"].clone();
            let (bname, policy, bub) = match st.get_bundle(&bid, ver) {
                Ok((_, doc)) => (
                    doc["metadata"]["name"]
                        .as_str()
                        .unwrap_or(&bid)
                        .to_string(),
                    doc["escalation_policy"]["instructions"]
                        .as_str()
                        .unwrap_or("Monitor execution, resolve routine clarifications, and escalate ambiguous decisions.")
                        .to_string(),
                    doc["escalation_policy"]["bubble_to_parent"]
                        .as_bool()
                        .unwrap_or(true),
                ),
                Err(_) => (
                    bid.clone(),
                    "Monitor execution and summarize results for the user.".to_string(),
                    true,
                ),
            };
            let steps = st.get_step_executions_full(run_id).unwrap_or_default();
            let artifacts = st.list_artifacts(run_id).unwrap_or_default();
            let adir = st.data_dir().join("runs").join(run_id).join("artifacts");
            (bid, bname, status, inputs, policy, bub, steps, artifacts, adir)
        };

        let inputs_pretty = serde_json::to_string_pretty(&inputs).unwrap_or_else(|_| "{}".to_string());
        let step_lines: String = if steps.is_empty() {
            "  (none recorded yet)".to_string()
        } else {
            steps
                .iter()
                .map(|s| {
                    let sid = s["step_id"].as_str().unwrap_or("");
                    let bid = s["branch_id"].as_str().unwrap_or("");
                    let st = s["status"].as_str().unwrap_or("");
                    let seat = s["seat_id"].as_str().unwrap_or("-");
                    if bid.is_empty() {
                        format!("  - {sid}: {st} (seat={seat})")
                    } else {
                        format!("  - {sid}.{bid}: {st} (seat={seat})")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let art_lines: String = if artifacts.is_empty() {
            "  (none yet)".to_string()
        } else {
            artifacts
                .iter()
                .map(|a| {
                    let name = a["name"].as_str().unwrap_or("");
                    let path = a["path"].as_str().unwrap_or("");
                    format!("  - {name} ({path})")
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut output_preview = String::new();
        if matches!(status.as_str(), "completed" | "failed") && !artifacts.is_empty() {
            // Inline a compact preview of the most recent/final output artifact(s)
            for a in artifacts.iter().rev().take(2) {
                if let Some(name) = a["name"].as_str() {
                    let p = artifacts_dir.join(name);
                    if let Ok(raw) = fs::read_to_string(&p) {
                        let snippet: String = raw.chars().take(1800).collect();
                        output_preview.push_str(&format!(
                            "\n### Artifact Preview: `{name}`\n{snippet}\n"
                        ));
                    }
                }
            }
        }

        let mode_instruction = if matches!(status.as_str(), "completed" | "failed" | "cancelled") {
            format!(
                "This run has already finished with status `{status}`. Read any remaining artifacts with `lattice run artifact-read {run_id} <name>` if needed, briefly confirm you have the full run context loaded, and be ready to summarize or answer any follow-up questions about the results."
            )
        } else {
            format!(
                "This run is currently `{status}`. Monitor execution (`lattice run graph {run_id}`, `lattice seat list {run_id}`, `lattice run artifacts {run_id}`), mediate clarifications/escalations (`lattice escalation list` / `respond`) per the escalation policy (bubble_to_parent={bubble}), and summarize the final results once complete."
            )
        };

        format!(
            "You are the dedicated **Bundle Coordinator Seat** (`{run_id}:coordinator`) for Lattice Bundle Run `{run_id}` (`{bundle_name}` / `{bundle_id}`, current status: `{status}`).\n\
            You — NOT the Orchestrator — are the mediation and reporting layer for this Bundle Run.\n\n\
            ## Original User Request & Run Inputs\n\
            ```json\n{inputs_pretty}\n```\n\n\
            ## Current Step Statuses\n{step_lines}\n\n\
            ## Persisted Artifacts\n{art_lines}\n{output_preview}\n\
            ## Escalation Policy\n> {policy_instr}\n\n\
            ## Available CLI Commands (LATTICE_ENV=1, `lattice` on PATH)\n\
            - `lattice run get {run_id}`\n\
            - `lattice run graph {run_id}`\n\
            - `lattice run artifacts {run_id}`\n\
            - `lattice run artifact-read {run_id} <artifact_name>`\n\
            - `lattice seat list {run_id}` / `lattice seat transcript <seat_id>`\n\
            - `lattice escalation list` / `lattice escalation respond <record_id> \"<answer>\"`\n\n\
            Do NOT edit repository code yourself. {mode_instruction}"
        )
    }

    /// Spins up the dedicated Bundle Coordinator Seat (`{run_id}:coordinator`) that watches
    /// and mediates this Bundle Run (so the Orchestrator never has to poll or monitor bundles).
    fn spin_up_bundle_coordinator(
        &self,
        run_id: &str,
        bundle_id: &str,
        doc: &Value,
        inputs: &Value,
        harness_override: Option<&str>,
    ) {
        let coord_seat_id = format!("{run_id}:coordinator");
        if self.pty.is_alive(&coord_seat_id) {
            return;
        }
        let policy_instr = doc["escalation_policy"]["instructions"]
            .as_str()
            .unwrap_or("Monitor step execution, resolve routine clarifications, and escalate ambiguous decisions.");
        let bubble = doc["escalation_policy"]["bubble_to_parent"]
            .as_bool()
            .unwrap_or(true);
        let (coord_harness, coord_model, coord_effort, resolved) = {
            let st = self.store.lock().unwrap();
            let settings = st.load_settings().unwrap_or_else(|_| json!({}));
            let explicit_h = doc["escalation_policy"]["coordinator"]["harness"]
                .as_str()
                .map(String::from);
            let settings_h = settings["orchestrator_harness"].as_str().map(String::from);
            let h = if let Some(ov) = harness_override.map(str::trim).filter(|s| !s.is_empty()) {
                ov.to_string()
            } else {
                explicit_h
                    .or_else(|| settings_h.clone())
                    .unwrap_or_else(lattice_adapters::default_installed_orchestrator_harness)
            };
            let inherited_model = if settings_h.as_deref() == Some(h.as_str()) {
                settings["orchestrator_model"]
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != "default")
                    .map(String::from)
            } else {
                None
            };
            let m = doc["escalation_policy"]["coordinator"]["model"]
                .as_str()
                .map(String::from)
                .or(inherited_model);
            let e = settings["orchestrator_reasoning_effort"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != "default")
                .map(String::from);
            let mut r = st
                .resolve_harness(&h)
                .unwrap_or_else(|_| resolve_harness_profile(&h, &[], &[]));
            if let Some(ref mm) = m {
                r.model = Some(mm.clone());
            }
            if let Some(ref ee) = e {
                r.reasoning_effort = Some(ee.clone());
            }
            (h, m, e, r)
        };

        let cwd = inputs
            .get("repo")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let cwd_str = cwd.display().to_string();

        {
            let mut st = self.store.lock().unwrap();
            let _ = st.ensure_delegate_seat(
                run_id,
                &coord_seat_id,
                "coordinator",
                &coord_harness,
                Some(&cwd_str),
            );
            let _ = st.update_seat_state(&coord_seat_id, "running", Some(&coord_harness), Some(&cwd_str));
            let _ = st.append_transcript(
                run_id,
                &coord_seat_id,
                None,
                "system",
                &format!(
                    "Bundle Coordinator Seat started for {bundle_id} (run={run_id}, harness={coord_harness}, model={:?}, effort={:?}). Escalation policy: {policy_instr}",
                    coord_model, coord_effort
                ),
                &json!({ "kind": "coordinator_bootstrap", "bundle_id": bundle_id, "bubble_to_parent": bubble }),
            );
        }
        self.register_active_seat(
            run_id,
            &coord_seat_id,
            "coordinator",
            &coord_harness,
            "running",
            Some(cwd_str.clone()),
        );

        // For offline/test `mock` runs or when no runtime_dir is configured, keep a lightweight virtual screen.
        if resolved.provider == "mock" || self.runtime_dir.is_none() {
            self.pty.ensure_virtual_screen(&coord_seat_id, 110, 30);
            self.pty.feed_virtual(
                &coord_seat_id,
                format!(
                    "\x1b[1;36m[coordinator] Watching Bundle Run {run_id} ({bundle_id})\x1b[0m\r\nPolicy: {policy_instr}\r\n"
                )
                .as_bytes(),
            );
            return;
        }

        let brief = self.build_coordinator_brief(run_id);

        let rt_dir = self.runtime_dir.clone().unwrap();
        let pty = self.pty.clone();
        let seat_id_bg = coord_seat_id.clone();
        let run_id_bg = run_id.to_string();
        let mcp_url_bg = build_seat_mcp_url(Some(&rt_dir), &coord_seat_id);
        let active_seats_bg = self.active_seats.clone();
        tokio::task::spawn_blocking(move || {
            // If the run already finished before this background thread started spawning, abort immediately!
            let still_active = active_seats_bg
                .read()
                .map(|m| m.contains_key(&seat_id_bg))
                .unwrap_or(false);
            if !still_active {
                return;
            }
            let Ok(pty_cmd) = build_interactive_pty_command(
                &resolved,
                &cwd,
                Some(&brief),
                None,
                true,
                Some(&rt_dir),
            ) else {
                return;
            };
            let mut env_map = HashMap::from([
                ("LATTICE_ENV".to_string(), "1".to_string()),
                ("LATTICE_ROLE".to_string(), "coordinator".to_string()),
                ("LATTICE_RUN_ID".to_string(), run_id_bg),
                ("LATTICE_SEAT_ID".to_string(), seat_id_bg.clone()),
                ("LATTICE_RUNTIME_DIR".to_string(), rt_dir.display().to_string()),
                ("SHELL".to_string(), lattice_core::default_bash_path().to_string()),
            ]);
            if let Some(mcp_url) = mcp_url_bg {
                env_map.insert("LATTICE_MCP_URL".to_string(), mcp_url);
            }
            let mut path_parts = Vec::new();
            if let Ok(exe) = std::env::current_exe()
                && let Some(dir) = exe.parent()
            {
                path_parts.push(dir.display().to_string());
            }
            if let Ok(cur_path) = std::env::var("PATH")
                && !cur_path.is_empty()
            {
                path_parts.push(cur_path);
            }
            #[cfg(target_os = "macos")]
            {
                let joined = path_parts.join(":");
                for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
                    if !joined.split(':').any(|p| p == extra) {
                        path_parts.push(extra.to_string());
                    }
                }
            }
            if !path_parts.is_empty() {
                let sep = if cfg!(windows) { ";" } else { ":" };
                env_map.insert("PATH".to_string(), path_parts.join(sep));
            }
            for (k, v) in pty_cmd.env_set {
                env_map.insert(k, v);
            }
            let spec = PtySpawnSpec {
                seat_id: seat_id_bg.clone(),
                program: pty_cmd.program,
                args: pty_cmd.args,
                cwd,
                cols: 110,
                rows: 32,
                env: env_map,
                env_remove: pty_cmd.env_remove,
                sandbox: None,
            };
            let _ = pty.spawn(spec);
            // Re-check after spawn in case run completed/cancelled concurrently during fork+exec
            let still_active_after = active_seats_bg
                .read()
                .map(|m| m.contains_key(&seat_id_bg))
                .unwrap_or(false);
            if !still_active_after {
                pty.kill(&seat_id_bg);
            }
        });
    }

    /// Returns the live Bundle Graph snapshot hydrated with real-time per-tool-call `LiveActivity`.
    pub fn get_live_bundle_graph(&self, run_id: &str) -> Result<BundleGraphSnapshot, StorageError> {
        let mut graph = self.store.lock().unwrap().get_bundle_graph(run_id)?;
        for node in &mut graph.nodes {
            if let Some(sid) = &node.seat_id {
                node.live_activity = self.activity.get(sid);
            }
        }
        Ok(graph)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    fn emit_event(&self, method: &str, params: Value) {
        let _ = self.events.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    /// Resolves the effective native OS sandbox policy for a worker seat by taking the stricter
    /// of the active `SecurityProfile.sandbox_mode` and the role's `permissions.sandbox`.
    fn resolve_seat_sandbox_policy(
        &self,
        role_def: &Value,
        worktree: &Path,
    ) -> lattice_sandbox::SandboxPolicy {
        let profile_mode_str = {
            let st = self.store.lock().unwrap();
            let active = st.active_security_profile_name();
            st.get_security_profile(&active)
                .map(|p| match p.sandbox_mode {
                    lattice_storage::SandboxProfileMode::Strict => "strict",
                    lattice_storage::SandboxProfileMode::Standard => "standard",
                    lattice_storage::SandboxProfileMode::Off => "off",
                })
                .unwrap_or("standard")
        };
        let role_mode = role_def["permissions"]["sandbox"].as_str();
        let mode = lattice_sandbox::resolve_effective_sandbox_mode(profile_mode_str, role_mode);
        let mut pol = lattice_sandbox::SandboxPolicy::for_worktree(mode, worktree.to_path_buf());
        if role_def["permissions"]["network"].as_str() == Some("none") {
            pol.allow_network = false;
        }
        pol
    }

    /// Spawns a filtered `SeatSocketProxy` when OS sandboxing is active and a local daemon
    /// `control.sock` exists, repointing `LATTICE_RUNTIME_DIR` inside the sandbox so worker
    /// agents NEVER mount or see the real host runtime directory or `control.token`.
    fn maybe_spawn_seat_proxy(
        &self,
        policy: &lattice_sandbox::SandboxPolicy,
        seat_id: &str,
        seat_token: &str,
        extra_env: &mut HashMap<String, String>,
    ) -> Option<lattice_sandbox::SeatSocketProxy> {
        if policy.mode == lattice_sandbox::SandboxMode::Off {
            return None;
        }
        let rt_dir = std::env::var("LATTICE_RUNTIME_DIR").ok()?;
        let upstream_sock = PathBuf::from(rt_dir.trim()).join("control.sock");
        if !upstream_sock.exists() {
            return None;
        }
        match lattice_sandbox::SeatSocketProxy::spawn(
            upstream_sock,
            seat_id.to_string(),
            seat_token.to_string(),
        ) {
            Ok(proxy) => {
                extra_env.insert(
                    "LATTICE_RUNTIME_DIR".to_string(),
                    proxy.runtime_dir().display().to_string(),
                );
                Some(proxy)
            }
            Err(_) => None,
        }
    }

    fn emit_graph_update(&self, run_id: &str) {
        let graph_res = { self.store.lock().unwrap().get_bundle_graph(run_id) };
        if let Ok(graph) = graph_res
            && let Ok(val) = serde_json::to_value(graph)
        {
            self.emit_event("event.bundle_graph.updated", val);
        }
    }

    /// Spawns asynchronous execution of a newly created or resumed Bundle Run.
    pub fn spawn_run(&self, run_id: String, harness_override: Option<String>) {
        self.run_overrides
            .lock()
            .unwrap()
            .insert(run_id.clone(), harness_override.clone());
        let engine = self.clone();
        tokio::spawn(async move {
            // Brief grace pause so concurrent `bundle.start` burst RPCs commit and reply (<2ms)
            // before background coordinator & worktree provisioning touches Fjall/fork-exec.
            tokio::time::sleep(std::time::Duration::from_millis(12)).await;
            let _ = engine.execute_run(&run_id, harness_override).await;
        });
    }

    /// Cancels a run and cascades to child runs both in SQLite and in-flight tokio tasks (`ADR-0012`).
    pub fn cancel_run(&self, run_id: &str) -> Result<Vec<String>, RuntimeError> {
        let cancelled = { self.store.lock().unwrap().cancel_bundle_run(run_id)? };
        {
            let cancels = self.active_cancels.lock().unwrap();
            for rid in &cancelled {
                if let Some(tx) = cancels.get(rid) {
                    let _ = tx.send(true);
                }
            }
        }
        // Also terminate any live PTYs belonging to Seats of the cancelled runs
        // and immediately unreference them from the active seat registry.
        for rid in &cancelled {
            let seats = { self.store.lock().unwrap().list_seats(rid).unwrap_or_default() };
            let mut killed_sids = Vec::new();
            for s in seats {
                if let Some(sid) = s["seat_id"].as_str() {
                    self.shutdown_seat(rid, sid, "cancelled");
                    killed_sids.push(sid.to_string());
                }
            }
            let coord_sid = format!("{rid}:coordinator");
            if !killed_sids.iter().any(|s| s == &coord_sid) {
                self.shutdown_seat(rid, &coord_sid, "cancelled");
            }
            self.emit_graph_update(rid);
            self.emit_event(
                "event.run.status_changed",
                json!({ "run_id": rid, "status": "cancelled" }),
            );
        }
        Ok(cancelled)
    }

    /// Cancels (if active) and permanently deletes a Bundle Run and all nested child runs.
    pub fn delete_run(&self, run_id: &str) -> Result<Vec<String>, RuntimeError> {
        // Best-effort cancel first so running tasks & PTYs stop cleanly before SQLite deletion
        let _ = self.cancel_run(run_id);
        let (deleted_runs, deleted_seats) = { self.store.lock().unwrap().delete_bundle_run(run_id)? };
        {
            if let Ok(mut active) = self.active_seats.write() {
                for sid in &deleted_seats {
                    active.remove(sid);
                }
            }
        }
        for sid in &deleted_seats {
            self.pty.kill(sid);
            self.activity.clear_seat(sid);
            self.emit_event(
                "event.seat.shutdown",
                json!({ "run_id": run_id, "seat_id": sid, "status": "deleted" }),
            );
        }
        {
            let mut cancels = self.active_cancels.lock().unwrap();
            let mut overrides = self.run_overrides.lock().unwrap();
            for rid in &deleted_runs {
                cancels.remove(rid);
                overrides.remove(rid);
            }
        }
        let data_dir = self.store.lock().unwrap().data_dir().to_path_buf();
        for rid in &deleted_runs {
            crate::worktree::cleanup_run_worktrees(&data_dir, rid);
            self.emit_event("event.run.deleted", json!({ "run_id": rid }));
        }
        // Re-sweep after 600ms in case an in-flight cancelling step wrote a final artifact right after cancel_run.
        if !deleted_runs.is_empty()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let dd = data_dir;
            let rids = deleted_runs.clone();
            handle.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                let _ = tokio::task::spawn_blocking(move || {
                    for rid in &rids {
                        crate::worktree::cleanup_run_worktrees(&dd, rid);
                    }
                })
                .await;
            });
        }
        Ok(deleted_runs)
    }

    /// Answers a pending escalation, writes a durable `response` into the blocked Seat's mailbox,
    /// and resumes execution (even across daemon restarts! `AT-03`, `AT-06`).
    pub fn respond_to_escalation(
        &self,
        record_id: &str,
        answer: &str,
        harness_override: Option<String>,
    ) -> Result<Value, RuntimeError> {
        let rec = self.store.lock().unwrap().resolve_record(
            record_id,
            "resolved",
            &json!({ "answer": answer }),
        )?;
        let run_id = rec["run_id"].as_str().unwrap_or_default().to_string();
        let seat_id = rec["seat_id"].as_str().map(String::from);
        let correlation_id = rec["correlation_id"]
            .as_str()
            .unwrap_or("corr_esc")
            .to_string();

        if let Some(sid) = &seat_id {
            let msg = DurableMessage {
                message_id: format!("msg_{}", Uuid::now_v7().simple()),
                run_id: run_id.clone(),
                correlation_id,
                source_seat_id: "$orchestrator".to_string(),
                destination_seat_id: sid.clone(),
                msg_type: MessageType::Response,
                timestamp: UtcDateTime::now().to_rfc3339(),
                delivery_status: DeliveryStatus::Queued,
                idempotency_key: Some(format!("esc_resp:{record_id}")),
                parts: vec![Part::Text {
                    text: format!("escalation_answer: {answer}"),
                }],
                artifacts: vec![],
            };
            let mut st = self.store.lock().unwrap();
            let _ = st.record_message(&msg);
            let _ = st.append_transcript(
                &run_id,
                sid,
                None,
                "user",
                &format!("Escalation answer ({record_id}): {answer}"),
                &json!({ "record_id": record_id, "kind": "escalation_response" }),
            );
        }

        // Wake in-memory waiting task, OR resume cleanly from SQLite if daemon restarted!
        let waiter = self.escalation_waiters.lock().unwrap().remove(record_id);
        if let Some(tx) = waiter {
            let _ = tx.send(answer.to_string());
        } else if !run_id.is_empty() {
            let ovr = harness_override.or_else(|| {
                self.run_overrides
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .cloned()
                    .flatten()
            });
            self.spawn_run(run_id, ovr);
        }

        Ok(rec)
    }

    /// Completes an active `interaction: interactive` step, letting the Bundle Graph advance
    /// along its `on_pass` transition (e.g. from interactive walkthrough -> wrap-up notes).
    pub fn finish_interactive_step(
        &self,
        run_id: &str,
        step_id: Option<&str>,
        note: Option<String>,
        harness_override: Option<String>,
    ) -> Result<Value, RuntimeError> {
        let resolved_step_id = if let Some(sid) = step_id.filter(|s| !s.trim().is_empty()) {
            sid.to_string()
        } else {
            let st = self.store.lock().unwrap();
            let steps = st.get_step_executions_full(run_id)?;
            steps
                .iter()
                .find(|row| {
                    row["status"].as_str() == Some("waiting")
                        && row
                            .get("last_error")
                            .and_then(|e| e.get("interactive"))
                            .and_then(|b| b.as_bool())
                            == Some(true)
                })
                .and_then(|row| row["step_id"].as_str().map(String::from))
                .ok_or_else(|| {
                    RuntimeError::Execution(format!(
                        "run '{run_id}' has no active waiting interactive step"
                    ))
                })?
        };

        let waiter = self
            .interactive_waiters
            .lock()
            .unwrap()
            .remove(&(run_id.to_string(), resolved_step_id.clone()));

        if let Some(tx) = waiter {
            let _ = tx.send(note.clone());
            return Ok(json!({
                "run_id": run_id,
                "step_id": resolved_step_id,
                "status": "resuming",
                "note": note,
            }));
        }

        // Daemon-restart fallback: if step was persisted as waiting+interactive in SQLite,
        // mark it passed and spawn_run to continue cleanly along on_pass.
        let found_waiting = {
            let mut st = self.store.lock().unwrap();
            let steps = st.get_step_executions_full(run_id)?;
            let target = steps.into_iter().find(|row| {
                row["step_id"].as_str() == Some(resolved_step_id.as_str())
                    && row["status"].as_str() == Some("waiting")
                    && row
                        .get("last_error")
                        .and_then(|e| e.get("interactive"))
                        .and_then(|b| b.as_bool())
                        == Some(true)
            });
            if let Some(row) = target {
                if let Some(seat_id) = row["seat_id"].as_str() {
                    if let Some(n) = note.as_deref().filter(|s| !s.trim().is_empty()) {
                        let _ = st.append_transcript(
                            run_id,
                            seat_id,
                            None,
                            "user",
                            &format!("Interactive step completed with note: {n}"),
                            &json!({ "kind": "interactive_finish" }),
                        );
                    }
                    let _ = st.update_seat_state(seat_id, "idle", None, None);
                }
                let outs = row.get("outputs").cloned();
                st.update_step_execution(
                    run_id,
                    &resolved_step_id,
                    "",
                    "passed",
                    None,
                    None,
                    None,
                    outs.as_ref(),
                    None,
                )?;
                // Queue the on_pass target step if present so crash-recovery resumes directly after the interactive step
                if let Ok(summary) = st.get_run_summary(run_id)
                    && let (Some(bid), Some(bver)) = (
                        summary["bundle_id"].as_str(),
                        summary["bundle_version"].as_str(),
                    )
                    && let Ok((_, doc)) = st.get_bundle(bid, Some(bver))
                {
                    let next_edge = &doc["graph"]["steps"][&resolved_step_id]["transitions"]["on_pass"];
                    let next_target = next_edge
                        .as_str()
                        .or_else(|| next_edge.get("target").and_then(|v| v.as_str()));
                    if let Some(target) = next_target
                        && !target.starts_with('$')
                    {
                        let _ = st.update_step_execution(
                            run_id, target, "", "queued", None, None, None, None, None,
                        );
                    }
                }
                st.update_run_status(run_id, "running", None, None)?;
                true
            } else {
                false
            }
        };

        if !found_waiting {
            return Err(RuntimeError::Execution(format!(
                "step '{resolved_step_id}' on run '{run_id}' is not waiting in interactive mode"
            )));
        }

        let ovr = harness_override.or_else(|| {
            self.run_overrides
                .lock()
                .unwrap()
                .get(run_id)
                .cloned()
                .flatten()
        });
        self.emit_graph_update(run_id);
        self.spawn_run(run_id.to_string(), ovr);
        Ok(json!({
            "run_id": run_id,
            "step_id": resolved_step_id,
            "status": "resuming_from_checkpoint",
            "note": note,
        }))
    }

    /// Swaps the harness occupying a persistent Seat, preserving history via a deterministic
    /// Draft 2020-12 `SwapHandoffPacket` (`AT-04`, `ADR-0015`).
    pub fn swap_seat_harness(
        &self,
        seat_id: &str,
        new_harness: &str,
        max_turns: usize,
        max_chars: usize,
    ) -> Result<Value, RuntimeError> {
        let new_raw_token = format!("st_{}", Uuid::now_v7().simple());
        let (run_id, role, from_harness, native_session, worktree_path, turns, pending_ids, artifacts) = {
            let st = self.store.lock().unwrap();
            let seat = st.get_seat(seat_id)?;
            let run_id = seat["run_id"].as_str().unwrap_or_default().to_string();
            let role = seat["role"].as_str().unwrap_or("agent").to_string();
            let from_harness = seat["current_harness"]
                .as_str()
                .unwrap_or("none")
                .to_string();
            let worktree_path = seat["worktree_path"].as_str().map(PathBuf::from);
            let native_session = st.get_latest_native_session(seat_id)?;
            let raw_turns = st.list_seat_transcripts(seat_id)?;
            let turns: Vec<RecentTurn> = raw_turns
                .iter()
                .map(|t| RecentTurn {
                    seq: t["seq"].as_i64().unwrap_or(0),
                    role: t["role"].as_str().unwrap_or("assistant").to_string(),
                    event_kind: "transcript".to_string(),
                    content_text: t["content_text"].as_str().unwrap_or_default().to_string(),
                })
                .collect();
            let pending_ids: Vec<String> = st
                .poll_mailbox(seat_id)?
                .iter()
                .filter_map(|m| m["message_id"].as_str().map(String::from))
                .collect();
            let artifacts = st.list_artifacts(&run_id)?;
            (
                run_id,
                role,
                from_harness,
                native_session,
                worktree_path,
                turns,
                pending_ids,
                artifacts,
            )
        };

        let wt_snapshot = worktree_path.as_deref().and_then(inspect_worktree);
        let step_id = seat_id.rsplit(':').next().unwrap_or("step");
        let (fidelity, packet) = build_swap_handoff_packet(
            &run_id,
            seat_id,
            &from_harness,
            new_harness,
            native_session,
            step_id,
            &role,
            "Continue assigned Seat work from SwapHandoffPacket.",
            "Meet original step completion criteria.",
            &turns,
            max_turns.max(1),
            max_chars.max(256),
            pending_ids,
            artifacts,
            wt_snapshot,
        );

        let fidelity_str = match fidelity {
            FidelityTier::NativeResume => "native_resume",
            FidelityTier::ReconstructedHistory => "reconstructed_history",
            FidelityTier::SummaryOnly => "summary_only",
        };

        let (prev, new_inst_id) = {
            let mut st = self.store.lock().unwrap();
            let swapped = st.swap_seat_harness(seat_id, new_harness, &new_raw_token)?;
            st.append_transcript(
                &run_id,
                seat_id,
                Some(&swapped.1),
                "event",
                &format!(
                    "Swapped seat harness {} -> {} (fidelity_tier={})",
                    swapped.0.as_deref().unwrap_or("none"),
                    new_harness,
                    fidelity_str
                ),
                &packet,
            )?;
            swapped
        };

        self.pty.ensure_virtual_screen(seat_id, 100, 30);
        self.pty.feed_virtual(
            seat_id,
            format!(
                "\r\n\x1b[1;35m[lattice] Seat harness swapped: {} -> {} (fidelity={})\x1b[0m\r\n",
                prev.as_deref().unwrap_or("none"),
                new_harness,
                fidelity_str
            )
            .as_bytes(),
        );
        self.emit_graph_update(&run_id);

        Ok(json!({
            "seat_id": seat_id,
            "run_id": run_id,
            "from_harness": prev.unwrap_or(from_harness),
            "to_harness": new_harness,
            "new_instance_id": new_inst_id,
            "fidelity_tier": fidelity_str,
            "packet": packet,
        }))
    }

    /// Executes bounded parallel delegate sub-jobs authorized by the parent role's `delegates` map.
    /// Deterministically enforces delegate role harness, model, reasoning_effort, read-only permissions,
    /// and `max_parallel` concurrency cap.
    pub async fn execute_delegates(
        &self,
        run_id: &str,
        parent_seat_id: &str,
        delegate_role: &str,
        tasks: Vec<String>,
    ) -> Result<Value, RuntimeError> {
        if tasks.is_empty() {
            return Err(RuntimeError::Execution(
                "delegate requires at least one --task slice".to_string(),
            ));
        }

        let (parent_role_name, delegate_spec, target_role_def, cwd, artifacts_dir) = {
            let st = self.store.lock().unwrap();
            let seat = st.get_seat(parent_seat_id)?;
            let seat_run_id = seat["run_id"].as_str().unwrap_or_default();
            if seat_run_id != run_id {
                return Err(RuntimeError::Execution(format!(
                    "FORBIDDEN_SCOPE: seat '{parent_seat_id}' does not belong to run '{run_id}'"
                )));
            }
            let parent_role_name = seat["role"].as_str().unwrap_or_default().to_string();
            let summary = st.get_run_summary(run_id)?;
            let bundle_id = summary["bundle_id"].as_str().unwrap_or_default().to_string();
            let pinned_ver = summary["bundle_version"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let (_, doc) = st.get_bundle(&bundle_id, Some(&pinned_ver))?;
            let parent_role_def = doc["roles"]
                .get(&parent_role_name)
                .ok_or_else(|| {
                    RuntimeError::Execution(format!("unknown parent role '{parent_role_name}'"))
                })?;
            let delegate_spec = parent_role_def
                .get("delegates")
                .and_then(|d| d.get(delegate_role))
                .cloned()
                .ok_or_else(|| {
                    RuntimeError::Execution(format!(
                        "FORBIDDEN_SCOPE: role '{parent_role_name}' is not authorized to delegate to '{delegate_role}'"
                    ))
                })?;
            let target_role_def = doc["roles"]
                .get(delegate_role)
                .cloned()
                .ok_or_else(|| {
                    RuntimeError::Execution(format!("unknown delegate role '{delegate_role}'"))
                })?;
            let repo_cwd = seat["worktree_path"]
                .as_str()
                .map(PathBuf::from)
                .or_else(|| {
                    summary["inputs"]["repo"]
                        .as_str()
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let artifacts_dir = st.data_dir().join("runs").join(run_id).join("artifacts");
            let _ = fs::create_dir_all(&artifacts_dir);
            (
                parent_role_name,
                delegate_spec,
                target_role_def,
                repo_cwd,
                artifacts_dir,
            )
        };

        let max_parallel = delegate_spec
            .get("max_parallel")
            .and_then(|v| v.as_u64())
            .unwrap_or(4)
            .clamp(1, 16) as usize;
        if tasks.len() > max_parallel {
            return Err(RuntimeError::Execution(format!(
                "delegate '{delegate_role}' allows at most max_parallel={max_parallel} tasks per fan-out (requested {})",
                tasks.len()
            )));
        }

        let harness = target_role_def["harness"]
            .as_str()
            .unwrap_or("codex")
            .to_string();
        let model = target_role_def["model"].as_str().map(String::from);
        let reasoning_effort = target_role_def["reasoning_effort"]
            .as_str()
            .map(String::from);
        let role_instr = target_role_def["instructions"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let fs_perm = target_role_def["permissions"]["filesystem"]
            .as_str()
            .unwrap_or("read_only");
        let workspace_mode = if fs_perm == "workspace_write" {
            "isolated_worktree".to_string()
        } else {
            "shared_read_only".to_string()
        };
        let resolved_harness = {
            self.store
                .lock()
                .unwrap()
                .resolve_harness(&harness)
                .ok()
        };

        let mut join_set = tokio::task::JoinSet::new();
        let batch_tag = &Uuid::now_v7().simple().to_string()[..6];
        for (idx, task) in tasks.into_iter().enumerate() {
            let eng = self.clone();
            let run_id = run_id.to_string();
            let parent_role_name = parent_role_name.clone();
            let delegate_role = delegate_role.to_string();
            let harness = harness.clone();
            let model = model.clone();
            let reasoning_effort = reasoning_effort.clone();
            let role_instr = role_instr.clone();
            let workspace_mode = workspace_mode.clone();
            let cwd = cwd.clone();
            let artifacts_dir = artifacts_dir.clone();
            let resolved_harness = resolved_harness.clone();
            let target_role_def = target_role_def.clone();
            let seat_id = format!(
                "{run_id}:{parent_role_name}.delegate.{delegate_role}.{batch_tag}.{}",
                idx + 1
            );

            join_set.spawn(async move {
                let seat_token = format!("st_{}", Uuid::now_v7().simple());
                let cwd_str = cwd.display().to_string();
                let instance_id = {
                    let mut st = eng.store.lock().unwrap();
                    let _ = st.ensure_delegate_seat(
                        &run_id,
                        &seat_id,
                        &delegate_role,
                        &harness,
                        Some(&cwd_str),
                    );
                    st.register_agent_instance(&seat_id, &harness, &seat_token)
                        .unwrap_or_else(|_| format!("inst_{}", Uuid::now_v7().simple()))
                };

                let (sandbox_policy, _seat_proxy) = {
                    let mut extra_env_tmp = HashMap::new();
                    extra_env_tmp.insert("LATTICE_RUN_ID".to_string(), run_id.clone());
                    extra_env_tmp.insert("LATTICE_SEAT_ID".to_string(), seat_id.clone());
                    extra_env_tmp.insert("LATTICE_SEAT_TOKEN".to_string(), seat_token.clone());
                    if let Some(ref rt) = eng.runtime_dir {
                        extra_env_tmp.insert("LATTICE_RUNTIME_DIR".to_string(), rt.display().to_string());
                    }
                    if let Some(mcp_url) = build_seat_mcp_url(eng.runtime_dir.as_deref(), &seat_id) {
                        extra_env_tmp.insert("LATTICE_MCP_URL".to_string(), mcp_url);
                    }
                    let pol = eng.resolve_seat_sandbox_policy(&target_role_def, &cwd);
                    let proxy = eng.maybe_spawn_seat_proxy(&pol, &seat_id, &seat_token, &mut extra_env_tmp);
                    let mut pol_final = pol;
                    if let Some(ref p) = proxy {
                        pol_final.seat_proxy_socket = Some(p.socket_path().to_path_buf());
                    }
                    ((pol_final, extra_env_tmp), proxy)
                };
                eng.register_active_seat(
                    &run_id,
                    &seat_id,
                    &delegate_role,
                    &harness,
                    "running",
                    Some(cwd_str.clone()),
                );
                let (sandbox_policy, seat_extra_env) = sandbox_policy;

                let prompt = format!(
                    "Role ({delegate_role}, delegated by {parent_role_name}): {role_instr}\n\nAssigned Recon / Sub-Job Task:\n{task}\n\nReturn a concise, evidence-backed summary with exact file paths and line numbers."
                );
                let inv = AdapterInvocation {
                    run_id: run_id.clone(),
                    step_id: format!("delegate.{delegate_role}"),
                    role: delegate_role.clone(),
                    seat_id: seat_id.clone(),
                    instance_id: instance_id.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    prompt,
                    cwd,
                    artifacts_dir,
                    workspace_mode,
                    resume_session_id: None,
                    previous_cumulative_tokens: None,
                    attempt_index: 1,
                    extra_env: seat_extra_env,
                    is_orchestrator: false,
                    activity: Some(eng.activity.clone()),
                    resolved_harness,
                    sandbox: Some(sandbox_policy),
                };

                let mut dlg_cancel_rx = eng
                    .active_cancels
                    .lock()
                    .unwrap()
                    .get(&run_id)
                    .map(|tx| tx.subscribe());
                let turn_res = if let Some(ref mut crx) = dlg_cancel_rx {
                    if *crx.borrow() {
                        Err(lattice_adapters::AdapterError::ExecutionFailed {
                            code: None,
                            message: "run cancelled".to_string(),
                        })
                    } else {
                        tokio::select! {
                            r = run_adapter_turn(&inv, &eng.pty) => r,
                            _ = crx.changed() => Err(lattice_adapters::AdapterError::ExecutionFailed {
                                code: None,
                                message: "run cancelled".to_string(),
                            }),
                        }
                    }
                } else {
                    run_adapter_turn(&inv, &eng.pty).await
                };
                match turn_res {
                    Ok(turn) => {
                        {
                            let mut st = eng.store.lock().unwrap();
                            let _ = st.update_instance_session(
                                &instance_id,
                                turn.native_session_id.as_deref(),
                                "exited",
                            );
                            let _ = st.append_transcript(
                                &run_id,
                                &seat_id,
                                Some(&instance_id),
                                "assistant",
                                &turn.assistant_text,
                                &json!({
                                    "record_kind": "delegate_result",
                                    "delegate_role": delegate_role,
                                    "slice": idx + 1,
                                    "latency_ms": turn.metrics.latency_ms,
                                }),
                            );
                        }
                        eng.shutdown_seat(&run_id, &seat_id, "completed");
                        (
                            idx,
                            json!({
                                "slice": idx + 1,
                                "seat_id": seat_id,
                                "task": task,
                                "status": "ok",
                                "text": turn.assistant_text,
                                "latency_ms": turn.metrics.latency_ms,
                            }),
                        )
                    }
                    Err(e) => {
                        {
                            let mut st = eng.store.lock().unwrap();
                            let _ = st.update_instance_session(&instance_id, None, "crashed");
                        }
                        eng.shutdown_seat(&run_id, &seat_id, "failed");
                        (
                            idx,
                            json!({
                                "slice": idx + 1,
                                "seat_id": seat_id,
                                "task": task,
                                "status": "failed",
                                "error": e.to_string(),
                            }),
                        )
                    }
                }
            });
        }

        let mut results: Vec<(usize, Value)> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(item) = res {
                results.push(item);
            }
        }
        results.sort_by_key(|(idx, _)| *idx);
        let ordered: Vec<Value> = results.into_iter().map(|(_, v)| v).collect();

        Ok(json!({
            "run_id": run_id,
            "parent_seat_id": parent_seat_id,
            "parent_role": parent_role_name,
            "delegate_role": delegate_role,
            "harness": harness,
            "model": model,
            "reasoning_effort": reasoning_effort,
            "max_parallel": max_parallel,
            "results": ordered,
        }))
    }

    /// Executes a pinned Bundle Run deterministically to completion, waiting state, failure, or cancel.
    pub fn execute_run<'a>(
        &'a self,
        run_id: &'a str,
        harness_override: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RuntimeError>> + Send + 'a>> {
        Box::pin(async move {
            let run_t0 = Instant::now();
            let trace_id = format!("tr_{}", Uuid::now_v7().simple());

            let (cancel_tx, cancel_rx) = watch::channel(false);
            self.active_cancels
                .lock()
                .unwrap()
                .insert(run_id.to_string(), cancel_tx);

            let res = self
                .execute_run_inner(run_id, harness_override, &trace_id, cancel_rx)
                .await;

            self.active_cancels.lock().unwrap().remove(run_id);

            let (bundle_id, pinned_ver, final_status) = {
                let st = self.store.lock().unwrap();
                match st.get_run_summary(run_id) {
                    Ok(s) => (
                        s["bundle_id"].as_str().unwrap_or("").to_string(),
                        s["bundle_version"].as_str().unwrap_or("").to_string(),
                        s["status"].as_str().unwrap_or("failed").to_string(),
                    ),
                    Err(_) => (String::new(), String::new(), "failed".to_string()),
                }
            };
            let span_status = if final_status == "completed" {
                "ok"
            } else {
                "error"
            };
            let _ = self.store.lock().unwrap().record_trace_span(
                &trace_id,
                None,
                Some(&bundle_id),
                Some(&pinned_ver),
                Some(run_id),
                None,
                Some("engine"),
                None,
                "bundle",
                "lattice.bundle.run",
                span_status,
                Some(run_t0.elapsed().as_millis() as i64),
                None,
                None,
                None,
                &json!({ "final_status": final_status }),
            );

            // Auto-capture a concise episodic run summary memory when semantic memory is enabled
            if final_status == "completed" && !bundle_id.is_empty() && bundle_id != "lattice.hotwash" {
                let mut st = self.store.lock().unwrap();
                if st.semantic_memory_enabled() {
                    let arts: Vec<String> = st
                        .list_artifacts(run_id)
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|a| a["name"].as_str().map(String::from))
                        .take(8)
                        .collect();
                    let art_note = if arts.is_empty() {
                        "no persisted artifacts".to_string()
                    } else {
                        format!("artifacts: {}", arts.join(", "))
                    };
                    let _ = st.upsert_memory(MemoryInput {
                        scope: "bundle".into(),
                        scope_key: bundle_id.clone(),
                        category: "episodic".into(),
                        title: format!("Completed run {} ({})", &run_id[..run_id.len().min(12)], bundle_id),
                        content: format!(
                            "Bundle {bundle_id}@{pinned_ver} completed in {:.1}s ({art_note}).",
                            run_t0.elapsed().as_secs_f64()
                        ),
                        tags: vec!["auto".into(), "run_completed".into()],
                        importance: Some(2),
                        source_run_id: Some(run_id.to_string()),
                        source_bundle_id: Some(bundle_id.clone()),
                        ..Default::default()
                    });
                }
            }

            // Inherently shut down the Bundle Coordinator Seat AND all remaining run seats
            // the instant a Bundle Run completes, fails, or cancels so zero background seat
            // processes linger eating host resources and expired seats vanish immediately from Agents.
            let coord_sid = format!("{run_id}:coordinator");
            let coord_final = match final_status.as_str() {
                "completed" => "completed",
                "cancelled" => "cancelled",
                "failed" => "failed",
                _ => "completed",
            };
            let run_seat_ids: Vec<String> = self
                .store
                .lock()
                .unwrap()
                .finalize_terminal_run_seats(run_id, coord_final)
                .unwrap_or_default();
            for sid in &run_seat_ids {
                self.shutdown_seat(run_id, sid, coord_final);
            }
            if !run_seat_ids.iter().any(|s| s == &coord_sid) {
                self.shutdown_seat(run_id, &coord_sid, coord_final);
            }

            self.emit_graph_update(run_id);
            self.emit_event(
                "event.run.status_changed",
                json!({ "run_id": run_id, "status": final_status }),
            );
            res
        })
    }

    async fn execute_run_inner(
        &self,
        run_id: &str,
        harness_override: Option<String>,
        trace_id: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Value, RuntimeError> {
        let (bundle_id, pinned_ver, doc, inputs, data_dir, existing_steps) = {
            let st = self.store.lock().unwrap();
            let summary = st.get_run_summary(run_id)?;
            let bundle_id = summary["bundle_id"].as_str().unwrap_or_default().to_string();
            let pinned_ver = summary["bundle_version"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let (_, doc) = st.get_bundle(&bundle_id, Some(&pinned_ver))?;
            let inputs = summary["inputs"].clone();
            let data_dir = st.data_dir().to_path_buf();
            let existing_steps = st.get_step_executions_full(run_id)?;
            (bundle_id, pinned_ver, doc, inputs, data_dir, existing_steps)
        };

        // Rehydrate prior outputs & resume point from SQLite (AT-03 crash recovery!)
        let mut step_outputs: HashMap<String, Value> = HashMap::new();
        let mut resume_step: Option<String> = None;
        for row in &existing_steps {
            let sid = row["step_id"].as_str().unwrap_or_default();
            let bid = row["branch_id"].as_str().unwrap_or_default();
            let status = row["status"].as_str().unwrap_or_default();
            if let Some(outs) = row.get("outputs").and_then(|v| v.as_object()) {
                for (k, v) in outs {
                    let key = if bid.is_empty() {
                        format!("steps.{sid}.outputs.{k}")
                    } else {
                        format!("steps.{sid}.branches.{bid}.outputs.{k}")
                    };
                    step_outputs.insert(key, v.clone());
                }
            }
            if bid.is_empty()
                && matches!(status, "waiting" | "running" | "queued")
                && resume_step.is_none()
            {
                resume_step = Some(sid.to_string());
            }
        }

        let mut current_step = resume_step.unwrap_or_else(|| {
            doc["graph"]["entry"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        });

        self.store
            .lock()
            .unwrap()
            .update_run_status(run_id, "running", None, None)?;
        // Spin up the dedicated Bundle Coordinator Seat (`{run_id}:coordinator`) off the async worker pool
        // so fork/exec/PTY creation never stalls concurrent control RPCs.
        {
            let eng = self.clone();
            let rid = run_id.to_string();
            let bid = bundle_id.clone();
            let doc_bg = doc.clone();
            let inputs_bg = inputs.clone();
            let hov_bg = harness_override.clone();
            let _ = tokio::task::spawn_blocking(move || {
                eng.spin_up_bundle_coordinator(&rid, &bid, &doc_bg, &inputs_bg, hov_bg.as_deref());
            })
            .await;
        }
        self.emit_graph_update(run_id);

        let artifacts_dir = data_dir.join("runs").join(run_id).join("artifacts");
        let _ = fs::create_dir_all(&artifacts_dir);

        let mut pending_feedback: Option<String> = None;
        let mut seat_cum_tokens: HashMap<String, (u64, u64)> = HashMap::new();

        loop {
            if *cancel_rx.borrow() {
                return Ok(json!({ "run_id": run_id, "status": "cancelled" }));
            }

            // Handle terminal pseudo-states
            match current_step.as_str() {
                "$complete" => {
                    let resolved_outputs =
                        resolve_bundle_outputs(&doc, run_id, &inputs, &artifacts_dir, &step_outputs);
                    let mut st = self.store.lock().unwrap();
                    st.update_run_status(run_id, "completed", Some(&resolved_outputs), None)?;
                    let _ = st.record_checkpoint(
                        run_id,
                        None,
                        "completed",
                        &json!({ "outputs": resolved_outputs }),
                    );
                    return Ok(json!({
                        "run_id": run_id,
                        "status": "completed",
                        "outputs": resolved_outputs,
                    }));
                }
                "$fail" => {
                    let err_obj = json!({ "reason": pending_feedback.unwrap_or_else(|| "step transitioned to $fail".into()) });
                    let mut st = self.store.lock().unwrap();
                    st.update_run_status(run_id, "failed", None, Some(&err_obj))?;
                    let _ = st.record_checkpoint(run_id, None, "failed", &err_obj);
                    return Ok(json!({ "run_id": run_id, "status": "failed", "error": err_obj }));
                }
                "$escalate" => {
                    let question = pending_feedback
                        .take()
                        .unwrap_or_else(|| "Run escalated to Coordinator / Orchestrator for human guidance.".into());
                    let answer = self
                        .invoke_dormant_coordinator(
                            run_id,
                            &bundle_id,
                            &pinned_ver,
                            None,
                            None,
                            &question,
                            trace_id,
                            cancel_rx.clone(),
                        )
                        .await?;
                    if answer.is_none() {
                        return Ok(json!({ "run_id": run_id, "status": "cancelled" }));
                    }
                    let resolved_outputs = json!({ "escalation_resolution": answer });
                    self.store.lock().unwrap().update_run_status(
                        run_id,
                        "completed",
                        Some(&resolved_outputs),
                        None,
                    )?;
                    return Ok(json!({
                        "run_id": run_id,
                        "status": "completed",
                        "outputs": resolved_outputs,
                    }));
                }
                _ => {}
            }

            let step_def = doc["graph"]["steps"]
                .get(&current_step)
                .cloned()
                .ok_or_else(|| {
                    RuntimeError::Execution(format!("unknown step '{current_step}' in graph"))
                })?;

            let kind = step_def["kind"].as_str().unwrap_or("agent");
            let step_t0 = Instant::now();

            let trigger = match kind {
                "agent" => {
                    self.run_agent_step(
                        run_id,
                        &bundle_id,
                        &pinned_ver,
                        &doc,
                        &current_step,
                        "",
                        &step_def,
                        &inputs,
                        &data_dir,
                        &artifacts_dir,
                        &mut step_outputs,
                        &mut pending_feedback,
                        &mut seat_cum_tokens,
                        harness_override.as_deref(),
                        trace_id,
                        cancel_rx.clone(),
                    )
                    .await?
                }
                "bundle" => {
                    self.run_nested_bundle_step(
                        run_id,
                        &current_step,
                        "",
                        &step_def,
                        &inputs,
                        &artifacts_dir,
                        &mut step_outputs,
                        &mut pending_feedback,
                        harness_override.as_deref(),
                    )
                    .await?
                }
                "parallel" => {
                    self.run_parallel_step(
                        run_id,
                        &bundle_id,
                        &pinned_ver,
                        &doc,
                        &current_step,
                        &step_def,
                        &inputs,
                        &data_dir,
                        &artifacts_dir,
                        &mut step_outputs,
                        &mut pending_feedback,
                        harness_override.as_deref(),
                        trace_id,
                        cancel_rx.clone(),
                    )
                    .await?
                }
                other => {
                    return Err(RuntimeError::Execution(format!(
                        "unsupported step kind '{other}'"
                    )));
                }
            };

            if *cancel_rx.borrow() {
                return Ok(json!({ "run_id": run_id, "status": "cancelled" }));
            }

            let _ = self.store.lock().unwrap().record_trace_span(
                trace_id,
                None,
                Some(&bundle_id),
                Some(&pinned_ver),
                Some(run_id),
                None,
                Some("engine"),
                None,
                "step",
                "lattice.step.execute",
                if trigger == "on_pass" { "ok" } else { "error" },
                Some(step_t0.elapsed().as_millis() as i64),
                None,
                None,
                None,
                &json!({ "step_id": current_step, "kind": kind, "trigger": trigger }),
            );

            // Evaluate transition & runtime-enforced cycle guard (ADR-0012)
            let next_step = self.resolve_transition(
                run_id,
                &current_step,
                &step_def,
                &trigger,
                &mut pending_feedback,
            )?;

            {
                let mut st = self.store.lock().unwrap();
                let _ = st.record_checkpoint(
                    run_id,
                    Some(&next_step),
                    "running",
                    &json!({ "completed_step": current_step, "trigger": trigger, "next_step": next_step }),
                );
            }
            self.emit_graph_update(run_id);
            current_step = next_step;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_agent_step(
        &self,
        run_id: &str,
        bundle_id: &str,
        bundle_version: &str,
        doc: &Value,
        step_id: &str,
        branch_id: &str,
        step_def: &Value,
        inputs: &Value,
        data_dir: &Path,
        artifacts_dir: &Path,
        step_outputs: &mut HashMap<String, Value>,
        pending_feedback: &mut Option<String>,
        seat_cum_tokens: &mut HashMap<String, (u64, u64)>,
        harness_override: Option<&str>,
        trace_id: &str,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<String, RuntimeError> {
        let role_name = step_def["role"].as_str().unwrap_or("default");
        let role_def = &doc["roles"][role_name];
        let seat_key = step_def
            .get("seat")
            .and_then(|v| v.as_str())
            .unwrap_or(if branch_id.is_empty() {
                step_id
            } else {
                branch_id
            });
        let seat_id = format!("{run_id}:{seat_key}");

        // Workspace provisioning (isolated_worktree | shared_read_only | none)
        let ws_mode = step_def["workspace"]["mode"]
            .as_str()
            .or_else(|| doc["workspace"]["default_mode"].as_str())
            .unwrap_or("shared_read_only");
        let repo_input_name = step_def["workspace"]["repo_input"]
            .as_str()
            .unwrap_or("repo");
        let repo_path = inputs
            .get(repo_input_name)
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("runs").join(run_id).join("scratch"));

        let (cwd, base_sha, wt_path_str) = match ws_mode {
            "isolated_worktree" => {
                let dd_bg = data_dir.to_path_buf();
                let rp_bg = repo_path.clone();
                let rid_bg = run_id.to_string();
                let sid_bg = seat_id.clone();
                let wt = tokio::task::spawn_blocking(move || {
                    provision_worktree(&dd_bg, &rp_bg, &rid_bg, &sid_bg)
                })
                .await
                .map_err(|e| RuntimeError::Execution(format!("worktree join error: {e}")))?
                .map_err(|e| RuntimeError::Execution(e.to_string()))?;
                let p_str = wt.path.display().to_string();
                (wt.path, wt.base_sha, Some(p_str))
            }
            "shared_read_only" => {
                if repo_path.exists() {
                    (repo_path, String::new(), None)
                } else {
                    let scratch = data_dir.join("runs").join(run_id).join("scratch");
                    let _ = fs::create_dir_all(&scratch);
                    (scratch, String::new(), None)
                }
            }
            _ => {
                let scratch = data_dir.join("runs").join(run_id).join("scratch");
                let _ = fs::create_dir_all(&scratch);
                (scratch, String::new(), None)
            }
        };

        let max_attempts = step_def
            .get("retry")
            .and_then(|r| r.get("max_attempts"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .max(1) as u32;

        let mut attempt = {
            let st = self.store.lock().unwrap();
            let existing = st.get_step_executions_full(run_id)?;
            existing
                .iter()
                .find(|r| {
                    r["step_id"].as_str() == Some(step_id)
                        && r["branch_id"].as_str() == Some(branch_id)
                })
                .and_then(|r| r["attempt_count"].as_i64())
                .unwrap_or(0) as u32
        };

        let mut tries_this_visit = 0u32;
        loop {
            if *cancel_rx.borrow() {
                return Ok("on_failure".to_string());
            }
            attempt += 1;
            tries_this_visit += 1;

            // Choose harness: explicit Seat swap wins > harness_override > role harness (resolving `auto`/`default`)
            let (effective_harness, effective_model_opt, resume_session_id, mailbox_notes, swap_packet_note) = {
                let mut st = self.store.lock().unwrap();
                let settings = st.load_settings().unwrap_or_else(|_| json!({}));
                let is_auto = |s: &str| {
                    let t = s.trim();
                    t.is_empty() || t.eq_ignore_ascii_case("auto") || t.eq_ignore_ascii_case("default")
                };
                let seat = st.get_seat(&seat_id)?;
                let swapped_h = seat["current_harness"].as_str().map(String::from);
                let role_h_raw = role_def["harness"].as_str().unwrap_or("auto").trim();
                let resolved_role_h = if !is_auto(role_h_raw) {
                    role_h_raw.to_string()
                } else {
                    let hw_h = if bundle_id == "lattice.hotwash" {
                        let hh = st.hotwash_harness();
                        if !is_auto(&hh) { Some(hh) } else { None }
                    } else {
                        None
                    };
                    hw_h.or_else(|| {
                        settings["worker_harness_override"]
                            .as_str()
                            .filter(|s| !is_auto(s))
                            .map(String::from)
                    })
                    .or_else(|| {
                        settings["worker_harness"]
                            .as_str()
                            .filter(|s| !is_auto(s))
                            .map(String::from)
                    })
                    .or_else(|| {
                        settings["orchestrator_harness"]
                            .as_str()
                            .filter(|s| !is_auto(s))
                            .map(String::from)
                    })
                    .unwrap_or_else(lattice_adapters::default_installed_orchestrator_harness)
                };
                let eff = swapped_h.unwrap_or_else(|| {
                    harness_override
                        .filter(|s| !is_auto(s))
                        .map(String::from)
                        .unwrap_or(resolved_role_h)
                });

                let role_m_raw = role_def["model"].as_str().unwrap_or("auto").trim();
                let eff_model = if bundle_id == "lattice.hotwash" {
                    let hm = st.hotwash_model();
                    if !is_auto(&hm) {
                        Some(hm)
                    } else if !is_auto(role_m_raw) {
                        Some(role_m_raw.to_string())
                    } else {
                        None
                    }
                } else if !is_auto(role_m_raw) {
                    Some(role_m_raw.to_string())
                } else {
                    None
                };

                let native_sid = st.get_latest_native_session(&seat_id)?;

                // Drain unacked durable mailbox responses (e.g. escalation answers, AT-06)
                let inbox = st.poll_mailbox(&seat_id)?;
                let mut notes = Vec::new();
                for msg in &inbox {
                    let mtype = msg["type"].as_str().unwrap_or("");
                    if matches!(mtype, "response" | "delegation") {
                        if let Some(parts) = msg["parts"].as_array() {
                            for p in parts {
                                if let Some(txt) = p.get("text").and_then(|v| v.as_str()) {
                                    notes.push(txt.to_string());
                                }
                            }
                        }
                        if let Some(mid) = msg["message_id"].as_str() {
                            let _ = st.ack_message(&seat_id, mid);
                        }
                    }
                }

                // Include most recent SwapHandoffPacket if Seat was swapped (AT-04)
                let transcripts = st.list_seat_transcripts(&seat_id)?;
                let swap_note = transcripts
                    .iter()
                    .rev()
                    .find(|t| {
                        t["structured"]["record_kind"].as_str() == Some("swap_handoff_packet")
                    })
                    .map(|t| format!("SwapHandoffPacket:\n{}", t["structured"]));

                (eff, eff_model, native_sid, notes, swap_note)
            };

            let seat_token = format!("st_{}", Uuid::now_v7().simple());
            let instance_id = {
                let mut st = self.store.lock().unwrap();
                st.update_step_execution(
                    run_id,
                    step_id,
                    branch_id,
                    "running",
                    Some(attempt as i64),
                    wt_path_str.as_deref(),
                    None,
                    None,
                    None,
                )?;
                st.update_seat_state(
                    &seat_id,
                    "running",
                    Some(&effective_harness),
                    wt_path_str.as_deref(),
                )?;
                st.register_agent_instance(&seat_id, &effective_harness, &seat_token)?
            };
            self.register_active_seat(
                run_id,
                &seat_id,
                role_name,
                &effective_harness,
                "running",
                wt_path_str.clone(),
            );
            self.emit_graph_update(run_id);

            // Render prompt with interpolated templates, mailbox responses, feedback, and swap packet
            let role_instr = role_def["instructions"].as_str().unwrap_or("");
            let raw_step_instr = step_def["instructions"].as_str().unwrap_or("");
            let rendered_instr = interpolate_template(
                raw_step_instr,
                run_id,
                inputs,
                artifacts_dir,
                step_outputs,
            );
            let completion_criteria = step_def["completion_criteria"].as_str().unwrap_or("");

            let mut prompt_parts = vec![
                format!("Role ({role_name}): {role_instr}"),
                format!("Step ({step_id}): {rendered_instr}"),
            ];
            if !completion_criteria.is_empty() {
                prompt_parts.push(format!("Completion Criteria: {completion_criteria}"));
            }
            if let Some(fb) = pending_feedback.take() {
                prompt_parts.push(format!("Reviewer / Prior Feedback:\n{fb}"));
            }
            if !mailbox_notes.is_empty() {
                prompt_parts.push(format!(
                    "Durable Mailbox Messages:\n{}",
                    mailbox_notes.join("\n")
                ));
            }
            if let Some(sw) = swap_packet_note {
                prompt_parts.push(sw);
            }

            // Stage 7 opt-in Long-Term Memory recall grouped by canonical form:
            // [PROCEDURAL] rules -> [SEMANTIC] facts -> [EPISODIC] events (CON-10 / AT-08: skipped when disabled!)
            if bundle_id != "lattice.hotwash" {
                let recalled_block: Option<String> = {
                    let mut st = self.store.lock().unwrap();
                    if st.semantic_memory_enabled() {
                        let cwd_s = cwd.display().to_string();
                        st.recall_for_step(
                            Some(&cwd_s),
                            Some(bundle_id),
                            &rendered_instr,
                            None,
                            6,
                        )
                        .ok()
                        .filter(|list| !list.is_empty())
                        .map(|list| {
                            let mut lines = vec![
                                "Relevant Long-Term Memories (derived context — verify against live files):".to_string(),
                            ];
                            for (kind, heading) in [
                                ("procedural", "PROCEDURAL (operational rules & process heuristics)"),
                                ("semantic", "SEMANTIC (repo/architecture facts & preferences)"),
                                ("episodic", "EPISODIC (recent run events & lessons)"),
                            ] {
                                let group: Vec<_> = list.iter().filter(|m| m.category == kind).collect();
                                if !group.is_empty() {
                                    lines.push(format!("### {heading}"));
                                    for m in group {
                                        let scope_tag = if m.scope_key.is_empty() {
                                            m.scope.clone()
                                        } else {
                                            format!("{}:{}", m.scope, m.scope_key)
                                        };
                                        lines.push(format!(
                                            "- [{scope_tag}] {}: {}",
                                            m.title, m.content
                                        ));
                                    }
                                }
                            }
                            lines.join("\n")
                        })
                    } else {
                        None
                    }
                };
                if let Some(mem_block) = recalled_block {
                    prompt_parts.push(mem_block);
                }
            }

            // If this role declares optional `delegates` or `lattice_telemetry` tool, provide
            // seat-scoped adapter credentials (ADR-0013: strictly scoped, never control token).
            let mut step_extra_env: HashMap<String, String> = HashMap::new();
            let has_telemetry_tool = role_def
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|t| t.as_str() == Some("lattice_telemetry")))
                .unwrap_or(false);
            let has_delegates = role_def
                .get("delegates")
                .and_then(|v| v.as_object())
                .map(|m| !m.is_empty())
                .unwrap_or(false);
            if has_delegates || has_telemetry_tool {
                if has_delegates
                    && let Some(delegates) = role_def.get("delegates").and_then(|v| v.as_object())
                {
                    let mut del_lines = vec![
                        "Allowed Parallel Delegate Sub-Jobs (deterministic fast helpers):"
                            .to_string(),
                    ];
                    for (drole, dcfg) in delegates {
                        let mp = dcfg
                            .get("max_parallel")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(4);
                        let purpose = dcfg
                            .get("purpose")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Parallel helper sub-job");
                        let target_model = doc["roles"]
                            .get(drole)
                            .and_then(|r| r["model"].as_str())
                            .unwrap_or("default");
                        let target_harness = doc["roles"]
                            .get(drole)
                            .and_then(|r| r["harness"].as_str())
                            .unwrap_or("default");
                        del_lines.push(format!(
                            "- `{drole}` (harness={target_harness}, model={target_model}, max_parallel={mp}): {purpose}\n  Invoke: `lattice seat delegate --role {drole} --task \"<slice 1>\" --task \"<slice 2>\"`"
                        ));
                    }
                    prompt_parts.push(del_lines.join("\n"));
                }

                step_extra_env.insert("LATTICE_RUN_ID".to_string(), run_id.to_string());
                step_extra_env.insert("LATTICE_SEAT_ID".to_string(), seat_id.clone());
                step_extra_env.insert("LATTICE_SEAT_TOKEN".to_string(), seat_token.clone());
                if let Some(mcp_url) = build_seat_mcp_url(self.runtime_dir.as_deref(), &seat_id) {
                    step_extra_env.insert("LATTICE_MCP_URL".to_string(), mcp_url);
                }
                if let Some(ref rt) = self.runtime_dir {
                    step_extra_env.insert("LATTICE_RUNTIME_DIR".to_string(), rt.display().to_string());
                } else if let Ok(rt) = std::env::var("LATTICE_RUNTIME_DIR")
                    && !rt.is_empty()
                {
                    step_extra_env.insert("LATTICE_RUNTIME_DIR".to_string(), rt);
                }
                if let Ok(exe) = std::env::current_exe()
                    && let Some(dir) = exe.parent()
                {
                    let cur_path = std::env::var("PATH").unwrap_or_default();
                    let new_path = if cur_path.is_empty() {
                        dir.display().to_string()
                    } else {
                        let sep = if cfg!(windows) { ";" } else { ":" };
                        format!("{}{sep}{cur_path}", dir.display())
                    };
                    step_extra_env.insert("PATH".to_string(), new_path);
                }
            }
            let prompt = prompt_parts.join("\n\n");

            let resolved_harness = {
                self.store
                    .lock()
                    .unwrap()
                    .resolve_harness(&effective_harness)
                    .ok()
            };
            // When model is `auto` (None) and the resolved profile doesn't pin one, auto-pick
            // the profile's discovered default model if available (or let the CLI use its native default).
            let final_model = effective_model_opt.or_else(|| {
                resolved_harness.as_ref().and_then(|rh| {
                    let cat = lattice_adapters::discover_catalog_for_profile(rh);
                    cat.default_model
                        .filter(|m| !m.is_empty() && m != "default" && m != "auto")
                })
            });
            let mut sandbox_policy = self.resolve_seat_sandbox_policy(&role_def, &cwd);
            let _seat_proxy = self.maybe_spawn_seat_proxy(
                &sandbox_policy,
                &seat_id,
                &seat_token,
                &mut step_extra_env,
            );
            if let Some(ref p) = _seat_proxy {
                sandbox_policy.seat_proxy_socket = Some(p.socket_path().to_path_buf());
            }

            let inv = AdapterInvocation {
                run_id: run_id.to_string(),
                step_id: step_id.to_string(),
                role: role_name.to_string(),
                seat_id: seat_id.clone(),
                instance_id: instance_id.clone(),
                harness: effective_harness.clone(),
                model: final_model,
                reasoning_effort: role_def["reasoning_effort"].as_str().map(String::from),
                prompt,
                cwd: cwd.clone(),
                artifacts_dir: artifacts_dir.to_path_buf(),
                workspace_mode: ws_mode.to_string(),
                resume_session_id,
                previous_cumulative_tokens: seat_cum_tokens.get(&seat_id).copied(),
                attempt_index: attempt,
                extra_env: step_extra_env,
                is_orchestrator: false,
                activity: Some(self.activity.clone()),
                resolved_harness,
                sandbox: Some(sandbox_policy),
            };

            let turn_started_at = std::time::SystemTime::now();
            if *cancel_rx.borrow() {
                return Ok("on_failure".to_string());
            }
            let mut turn_res = tokio::select! {
                res = run_adapter_turn(&inv, &self.pty) => res,
                _ = cancel_rx.changed() => {
                    // Dropping run_adapter_turn triggers kill_on_drop(true) + process-group reap
                    // immediately so zero hanging seat agents survive bundle.cancel / bundle.delete.
                    {
                        let mut st = self.store.lock().unwrap();
                        let _ = st.update_instance_session(&instance_id, None, "cancelled");
                    }
                    self.shutdown_seat(run_id, &seat_id, "cancelled");
                    return Ok("on_failure".to_string());
                }
            };
            // Transient startup resilience: if the harness exited/errored within 20s (e.g., cold-start
            // contention on shared `opencode serve --service` or brief 429 burst under 80+ concurrent
            // agents), retry once after a short cancel-aware backoff before marking the seat crashed.
            if turn_res.is_err()
                && !*cancel_rx.borrow()
                && turn_started_at.elapsed().unwrap_or_default().as_secs() < 20
            {
                let retry_cancelled = tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1500)) => false,
                    _ = cancel_rx.changed() => true,
                };
                if retry_cancelled || *cancel_rx.borrow() {
                    {
                        let mut st = self.store.lock().unwrap();
                        let _ = st.update_instance_session(&instance_id, None, "cancelled");
                    }
                    self.shutdown_seat(run_id, &seat_id, "cancelled");
                    return Ok("on_failure".to_string());
                }
                turn_res = tokio::select! {
                    res = run_adapter_turn(&inv, &self.pty) => res,
                    _ = cancel_rx.changed() => {
                        {
                            let mut st = self.store.lock().unwrap();
                            let _ = st.update_instance_session(&instance_id, None, "cancelled");
                        }
                        self.shutdown_seat(run_id, &seat_id, "cancelled");
                        return Ok("on_failure".to_string());
                    }
                };
            }
            let turn = match turn_res {
                Ok(t) => t,
                Err(e) => {
                    let msg = e.to_string();
                    let retry_again = tries_this_visit < max_attempts;
                    {
                        let mut st = self.store.lock().unwrap();
                        let _ = st.update_instance_session(&instance_id, None, "crashed");
                        let _ = st.update_seat_state(&seat_id, "crashed", None, None);
                        let _ = st.append_transcript(
                            run_id,
                            &seat_id,
                            Some(&instance_id),
                            "system",
                            &format!("Adapter error on attempt {attempt}: {msg}"),
                            &json!({ "error": msg }),
                        );
                        if !retry_again {
                            st.update_step_execution(
                                run_id,
                                step_id,
                                branch_id,
                                "failed",
                                Some(attempt as i64),
                                None,
                                None,
                                None,
                                Some(&json!({ "error": msg })),
                            )?;
                        }
                    }
                    if retry_again {
                        *pending_feedback = Some(format!("Previous attempt crashed: {msg}"));
                        continue;
                    }
                    self.shutdown_seat(run_id, &seat_id, "failed");
                    *pending_feedback = Some(msg);
                    return Ok("on_failure".to_string());
                }
            };

            if let Some(cum) = turn.cumulative_tokens {
                seat_cum_tokens.insert(seat_id.clone(), cum);
            }

            // Record transcript + local OTel agent span (CONV-02 nullable cost_usd)
            {
                let mut st = self.store.lock().unwrap();
                let _ = st.update_instance_session(
                    &instance_id,
                    turn.native_session_id.as_deref(),
                    "exited",
                );
                let _ = st.append_transcript(
                    run_id,
                    &seat_id,
                    Some(&instance_id),
                    "assistant",
                    &turn.assistant_text,
                    &json!({
                        "harness": effective_harness,
                        "attempt": attempt,
                        "metrics": turn.metrics,
                        "warnings": turn.warnings,
                    }),
                );
                let _ = st.record_trace_span(
                    trace_id,
                    None,
                    Some(bundle_id),
                    Some(bundle_version),
                    Some(run_id),
                    Some(&seat_id),
                    Some(&effective_harness),
                    None,
                    "agent",
                    "lattice.agent.invoke",
                    if matches!(turn.outcome, AdapterOutcome::Passed) {
                        "ok"
                    } else {
                        "error"
                    },
                    Some(turn.metrics.latency_ms as i64),
                    turn.metrics.input_tokens.map(|v| v as i64),
                    turn.metrics.output_tokens.map(|v| v as i64),
                    turn.metrics.cost_usd,
                    &json!({
                        "step_id": step_id,
                        "branch_id": branch_id,
                        "role": role_name,
                        "model": role_def["model"].as_str(),
                        "reasoning_effort": role_def["reasoning_effort"].as_str(),
                        "attempt": attempt,
                        "cached_input_tokens": turn.metrics.cached_input_tokens,
                        "tool_calls": turn.metrics.tool_calls,
                        "tool_breakdown": turn.metrics.tool_breakdown,
                    }),
                );
            }
            self.emit_event(
                "event.transcript.appended",
                json!({ "run_id": run_id, "seat_id": seat_id, "role": "assistant" }),
            );

            match turn.outcome {
                AdapterOutcome::ClarificationNeeded { question } => {
                    {
                        let mut st = self.store.lock().unwrap();
                        if st.semantic_memory_enabled() {
                            let _ = st.upsert_memory(MemoryInput {
                                scope: "bundle".into(),
                                scope_key: bundle_id.to_string(),
                                category: "episodic".into(),
                                title: format!("Escalation on step '{step_id}'"),
                                content: format!(
                                    "Agent requested clarification during {step_id}: {}",
                                    question.chars().take(300).collect::<String>()
                                ),
                                tags: vec!["auto".into(), "escalation".into(), step_id.to_string()],
                                importance: Some(3),
                                source_run_id: Some(run_id.to_string()),
                                source_bundle_id: Some(bundle_id.to_string()),
                                ..Default::default()
                            });
                        }
                        st.update_step_execution(
                            run_id,
                            step_id,
                            branch_id,
                            "waiting",
                            Some(attempt as i64),
                            None,
                            None,
                            None,
                            None,
                        )?;
                        st.update_seat_state(&seat_id, "waiting", None, None)?;
                    }
                    self.emit_graph_update(run_id);

                    let ans = self
                        .invoke_dormant_coordinator(
                            run_id,
                            bundle_id,
                            bundle_version,
                            Some(step_id),
                            Some(&seat_id),
                            &question,
                            trace_id,
                            cancel_rx.clone(),
                        )
                        .await?;
                    if ans.is_none() {
                        return Ok("on_failure".to_string());
                    }
                    tries_this_visit = tries_this_visit.saturating_sub(1);
                    continue;
                }
                AdapterOutcome::Rejected { feedback } => {
                    let mut outs = Map::new();
                    self.materialize_outputs(
                        run_id,
                        step_id,
                        branch_id,
                        step_def,
                        &turn.assistant_text,
                        &turn.emitted_outputs,
                        &cwd,
                        &base_sha,
                        artifacts_dir,
                        turn_started_at,
                        &mut outs,
                    )?;
                    {
                        let mut st = self.store.lock().unwrap();
                        if st.semantic_memory_enabled() {
                            let _ = st.upsert_memory(MemoryInput {
                                scope: "bundle".into(),
                                scope_key: bundle_id.to_string(),
                                category: "episodic".into(),
                                title: format!("Review rejection on step '{step_id}'"),
                                content: format!(
                                    "Step '{step_id}' rejected on attempt {attempt}: {}",
                                    feedback.chars().take(320).collect::<String>()
                                ),
                                tags: vec!["auto".into(), "rejection".into(), step_id.to_string()],
                                importance: Some(4),
                                source_run_id: Some(run_id.to_string()),
                                source_bundle_id: Some(bundle_id.to_string()),
                                ..Default::default()
                            });
                        }
                        st.update_step_execution(
                            run_id,
                            step_id,
                            branch_id,
                            "rejected",
                            Some(attempt as i64),
                            None,
                            None,
                            Some(&Value::Object(outs)),
                            Some(&json!({ "feedback": feedback })),
                        )?;
                    }
                    self.shutdown_seat(run_id, &seat_id, "completed");
                    *pending_feedback = Some(feedback);
                    return Ok("on_reject".to_string());
                }
                AdapterOutcome::Failed { reason } => {
                    if tries_this_visit < max_attempts {
                        *pending_feedback = Some(format!("Previous attempt failed: {reason}"));
                        continue;
                    }
                    {
                        let mut st = self.store.lock().unwrap();
                        if st.semantic_memory_enabled() {
                            let _ = st.upsert_memory(MemoryInput {
                                scope: "bundle".into(),
                                scope_key: bundle_id.to_string(),
                                category: "episodic".into(),
                                title: format!("Failure on step '{step_id}'"),
                                content: format!(
                                    "Step '{step_id}' failed after {attempt} attempt(s): {}",
                                    reason.chars().take(320).collect::<String>()
                                ),
                                tags: vec!["auto".into(), "failure".into(), step_id.to_string()],
                                importance: Some(4),
                                source_run_id: Some(run_id.to_string()),
                                source_bundle_id: Some(bundle_id.to_string()),
                                ..Default::default()
                            });
                        }
                        st.update_step_execution(
                            run_id,
                            step_id,
                            branch_id,
                            "failed",
                            Some(attempt as i64),
                            None,
                            None,
                            None,
                            Some(&json!({ "reason": reason })),
                        )?;
                    }
                    self.shutdown_seat(run_id, &seat_id, "failed");
                    *pending_feedback = Some(reason);
                    return Ok("on_failure".to_string());
                }
                AdapterOutcome::Passed => {
                    let mut outs = Map::new();
                    self.materialize_outputs(
                        run_id,
                        step_id,
                        branch_id,
                        step_def,
                        &turn.assistant_text,
                        &turn.emitted_outputs,
                        &cwd,
                        &base_sha,
                        artifacts_dir,
                        turn_started_at,
                        &mut outs,
                    )?;

                    if let Err(val_err) = validate_step_outputs(step_def, &outs, artifacts_dir) {
                        if tries_this_visit < max_attempts {
                            *pending_feedback =
                                Some(format!("Deterministic validation failed: {val_err}"));
                            continue;
                        }
                        {
                            let mut st = self.store.lock().unwrap();
                            st.update_step_execution(
                                run_id,
                                step_id,
                                branch_id,
                                "failed",
                                Some(attempt as i64),
                                None,
                                None,
                                Some(&Value::Object(outs)),
                                Some(&json!({ "validation_error": val_err })),
                            )?;
                        }
                        self.shutdown_seat(run_id, &seat_id, "failed");
                        *pending_feedback = Some(val_err);
                        return Ok("on_failure".to_string());
                    }

                    for (k, v) in &outs {
                        let key = if branch_id.is_empty() {
                            format!("steps.{step_id}.outputs.{k}")
                        } else {
                            format!("steps.{step_id}.branches.{branch_id}.outputs.{k}")
                        };
                        step_outputs.insert(key, v.clone());
                    }

                    // Interactive step hold: deliver opening brief/walkthrough, then pause in `waiting`
                    // with live resumable Seat PTY until the user finishes (`bundle.finish_step` / Ctrl-f).
                    let is_interactive = step_def
                        .get("interaction")
                        .and_then(|v| v.as_str())
                        == Some("interactive")
                        && branch_id.is_empty();
                    if is_interactive {
                        let (tx, rx) = oneshot::channel::<Option<String>>();
                        self.interactive_waiters
                            .lock()
                            .unwrap()
                            .insert((run_id.to_string(), step_id.to_string()), tx);
                        {
                            let mut st = self.store.lock().unwrap();
                            st.update_step_execution(
                                run_id,
                                step_id,
                                branch_id,
                                "waiting",
                                Some(attempt as i64),
                                None,
                                None,
                                Some(&Value::Object(outs.clone())),
                                Some(&json!({
                                    "interactive": true,
                                    "seat_id": seat_id,
                                    "step_id": step_id,
                                })),
                            )?;
                            st.update_seat_state(&seat_id, "waiting", None, None)?;
                            st.update_run_status(run_id, "waiting", None, None)?;
                        }
                        self.emit_graph_update(run_id);
                        self.emit_event(
                            "event.run.status_changed",
                            json!({
                                "run_id": run_id,
                                "status": "waiting",
                                "interactive": true,
                                "step_id": step_id,
                                "seat_id": seat_id,
                            }),
                        );

                        let finished_note = tokio::select! {
                            res = rx => {
                                match res {
                                    Ok(note) => Some(note),
                                    Err(_) => None,
                                }
                            }
                            _ = cancel_rx.changed() => {
                                self.interactive_waiters
                                    .lock()
                                    .unwrap()
                                    .remove(&(run_id.to_string(), step_id.to_string()));
                                return Ok("on_failure".to_string());
                            }
                        };

                        if let Some(Some(note)) = finished_note
                            && !note.trim().is_empty()
                        {
                            let mut st = self.store.lock().unwrap();
                            let _ = st.append_transcript(
                                run_id,
                                &seat_id,
                                Some(&instance_id),
                                "user",
                                &format!("Interactive step finished with note: {note}"),
                                &json!({ "kind": "interactive_finish" }),
                            );
                            outs.insert("user_note".to_string(), Value::String(note));
                        }
                        {
                            let mut st = self.store.lock().unwrap();
                            st.update_run_status(run_id, "running", None, None)?;
                        }
                    }

                    {
                        let mut st = self.store.lock().unwrap();
                        st.update_step_execution(
                            run_id,
                            step_id,
                            branch_id,
                            "passed",
                            Some(attempt as i64),
                            None,
                            None,
                            Some(&Value::Object(outs)),
                            None,
                        )?;
                    }
                    // Immediately shut down the seat process & unreference it once its task is complete!
                    self.shutdown_seat(run_id, &seat_id, "completed");
                    return Ok("on_pass".to_string());
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_nested_bundle_step(
        &self,
        parent_run_id: &str,
        step_id: &str,
        branch_id: &str,
        step_def: &Value,
        parent_inputs: &Value,
        artifacts_dir: &Path,
        step_outputs: &mut HashMap<String, Value>,
        pending_feedback: &mut Option<String>,
        harness_override: Option<&str>,
    ) -> Result<String, RuntimeError> {
        let child_bundle_id = step_def["bundle_ref"]["id"].as_str().ok_or_else(|| {
            RuntimeError::Execution(format!("step '{step_id}' missing bundle_ref.id"))
        })?;
        let child_ver = step_def["bundle_ref"]["version"].as_str();

        // Explicit child inputs + explicit workspace_bindings only (zero implicit write inheritance, ADR-0012)
        let mut child_inputs = Map::new();
        if let Some(inp) = step_def.get("inputs").and_then(|v| v.as_object()) {
            for (k, v) in inp {
                let val = if let Some(s) = v.as_str() {
                    Value::String(interpolate_template(
                        s,
                        parent_run_id,
                        parent_inputs,
                        artifacts_dir,
                        step_outputs,
                    ))
                } else {
                    v.clone()
                };
                child_inputs.insert(k.clone(), val);
            }
        }
        if let Some(wb) = step_def
            .get("workspace_bindings")
            .and_then(|v| v.as_object())
        {
            for (k, v) in wb {
                let val = if let Some(s) = v.as_str() {
                    Value::String(interpolate_template(
                        s,
                        parent_run_id,
                        parent_inputs,
                        artifacts_dir,
                        step_outputs,
                    ))
                } else {
                    v.clone()
                };
                child_inputs.insert(k.clone(), val);
            }
        }

        let (child_run_id, _) = {
            let mut st = self.store.lock().unwrap();
            let (crid, cver) = st.start_bundle_run(
                child_bundle_id,
                child_ver,
                &Value::Object(child_inputs),
                Some(parent_run_id),
                Some(step_id),
            )?;
            st.update_step_execution(
                parent_run_id,
                step_id,
                branch_id,
                "running",
                Some(1),
                None,
                Some(&crid),
                None,
                None,
            )?;
            (crid, cver)
        };
        self.emit_graph_update(parent_run_id);

        let child_res = self
            .execute_run(&child_run_id, harness_override.map(String::from))
            .await?;
        let child_status = child_res["status"].as_str().unwrap_or("failed");

        if child_status == "completed" {
            let outs = child_res
                .get("outputs")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            for (k, v) in &outs {
                let key = if branch_id.is_empty() {
                    format!("steps.{step_id}.outputs.{k}")
                } else {
                    format!("steps.{step_id}.branches.{branch_id}.outputs.{k}")
                };
                step_outputs.insert(key, v.clone());
            }
            self.store.lock().unwrap().update_step_execution(
                parent_run_id,
                step_id,
                branch_id,
                "passed",
                None,
                None,
                Some(&child_run_id),
                Some(&Value::Object(outs)),
                None,
            )?;
            Ok("on_pass".to_string())
        } else {
            self.store.lock().unwrap().update_step_execution(
                parent_run_id,
                step_id,
                branch_id,
                "failed",
                None,
                None,
                Some(&child_run_id),
                None,
                Some(&json!({ "child_run_id": child_run_id, "child_status": child_status })),
            )?;
            *pending_feedback = Some(format!(
                "Nested bundle run '{child_run_id}' ended with status '{child_status}'"
            ));
            Ok("on_failure".to_string())
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_parallel_step(
        &self,
        run_id: &str,
        bundle_id: &str,
        bundle_version: &str,
        doc: &Value,
        step_id: &str,
        step_def: &Value,
        inputs: &Value,
        data_dir: &Path,
        artifacts_dir: &Path,
        step_outputs: &mut HashMap<String, Value>,
        pending_feedback: &mut Option<String>,
        harness_override: Option<&str>,
        trace_id: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<String, RuntimeError> {
        let failure_mode = step_def
            .get("failure_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("fail_fast");
        let branches = step_def["branches"]
            .as_object()
            .cloned()
            .unwrap_or_default();

        self.store.lock().unwrap().update_step_execution(
            run_id,
            step_id,
            "",
            "running",
            Some(1),
            None,
            None,
            None,
            None,
        )?;
        self.emit_graph_update(run_id);

        let (branch_cancel_tx, branch_cancel_rx) = watch::channel(false);
        // Propagate parent run cancellation / deletion into every parallel branch immediately
        // so dropping `run_adapter_turn` triggers `kill_on_drop(true)` on every bwrap seat child.
        let mut parent_cancel_fwd = cancel_rx.clone();
        let fwd_tx = branch_cancel_tx.clone();
        let cancel_fwd_handle = tokio::spawn(async move {
            if !*parent_cancel_fwd.borrow() {
                let _ = parent_cancel_fwd.changed().await;
            }
            let _ = fwd_tx.send(true);
        });
        let mut handles = Vec::new();

        for (branch_id, branch_def) in branches {
            let engine = self.clone();
            let rid = run_id.to_string();
            let bid = bundle_id.to_string();
            let bver = bundle_version.to_string();
            let doc_c = doc.clone();
            let sid = step_id.to_string();
            let inp = inputs.clone();
            let ddir = data_dir.to_path_buf();
            let adir = artifacts_dir.to_path_buf();
            let mut local_outs = step_outputs.clone();
            let ovr = harness_override.map(String::from);
            let tid = trace_id.to_string();
            let br_rx = branch_cancel_rx.clone();
            let par_rx = cancel_rx.clone();

            handles.push(tokio::spawn(async move {
                let mut fb = None;
                let mut cum = HashMap::new();
                let bkind = branch_def["kind"].as_str().unwrap_or("agent");
                let trig = if *par_rx.borrow() || *br_rx.borrow() {
                    Ok("on_failure".to_string())
                } else if bkind == "bundle" {
                    engine
                        .run_nested_bundle_step(
                            &rid,
                            &sid,
                            &branch_id,
                            &branch_def,
                            &inp,
                            &adir,
                            &mut local_outs,
                            &mut fb,
                            ovr.as_deref(),
                        )
                        .await
                } else {
                    engine
                        .run_agent_step(
                            &rid,
                            &bid,
                            &bver,
                            &doc_c,
                            &sid,
                            &branch_id,
                            &branch_def,
                            &inp,
                            &ddir,
                            &adir,
                            &mut local_outs,
                            &mut fb,
                            &mut cum,
                            ovr.as_deref(),
                            &tid,
                            br_rx,
                        )
                        .await
                };
                (branch_id, trig, local_outs, fb)
            }));
        }

        let mut all_passed = true;
        let mut failure_reasons = Vec::new();
        for h in handles {
            match h.await {
                Ok((branch_id, Ok(trig), local_outs, fb)) => {
                    for (k, v) in local_outs {
                        if k.contains(&format!(".branches.{branch_id}.")) {
                            step_outputs.insert(k, v);
                        }
                    }
                    if trig != "on_pass" {
                        all_passed = false;
                        if failure_mode == "fail_fast" {
                            let _ = branch_cancel_tx.send(true);
                        }
                        failure_reasons.push(format!(
                            "branch '{branch_id}' returned '{trig}' ({})",
                            fb.unwrap_or_default()
                        ));
                    }
                }
                Ok((branch_id, Err(e), _, _)) => {
                    all_passed = false;
                    if failure_mode == "fail_fast" {
                        let _ = branch_cancel_tx.send(true);
                    }
                    failure_reasons.push(format!("branch '{branch_id}' error: {e}"));
                }
                Err(e) => {
                    all_passed = false;
                    failure_reasons.push(format!("branch join error: {e}"));
                }
            }
        }

        cancel_fwd_handle.abort();

        if *cancel_rx.borrow() {
            return Ok("on_failure".to_string());
        }

        if all_passed {
            self.store.lock().unwrap().update_step_execution(
                run_id,
                step_id,
                "",
                "passed",
                None,
                None,
                None,
                None,
                None,
            )?;
            Ok("on_pass".to_string())
        } else {
            let reason = failure_reasons.join("; ");
            self.store.lock().unwrap().update_step_execution(
                run_id,
                step_id,
                "",
                "failed",
                None,
                None,
                None,
                None,
                Some(&json!({ "branches_failed": reason })),
            )?;
            *pending_feedback = Some(reason);
            Ok("on_failure".to_string())
        }
    }

    /// Dormant Per-Run Coordinator (`CON-04`, `SEC-02`, `AT-06`):
    /// Wakes only on escalation/clarification, opens a durable escalation record, pauses the run
    /// with a durable checkpoint, and waits for Orchestrator/user resolution (or resumes cleanly after restart).
    #[allow(clippy::too_many_arguments)]
    async fn invoke_dormant_coordinator(
        &self,
        run_id: &str,
        bundle_id: &str,
        bundle_version: &str,
        step_id: Option<&str>,
        seat_id: Option<&str>,
        question: &str,
        trace_id: &str,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<Option<String>, RuntimeError> {
        let corr_id = format!("corr_{}", Uuid::now_v7().simple());
        let record_id = {
            let mut st = self.store.lock().unwrap();
            let rid = st.open_escalation_or_approval(
                "escalation",
                run_id,
                step_id,
                seat_id,
                &corr_id,
                "orchestrator",
                &json!({
                    "question": question,
                    "coordinator_note": "Dormant per-run Coordinator bubbled clarification to Orchestrator (SEC-02: no permission expansion).",
                }),
            )?;
            st.update_run_status(run_id, "waiting", None, None)?;
            let _ = st.record_checkpoint(
                run_id,
                step_id,
                "waiting",
                &json!({ "escalation_record_id": rid, "question": question }),
            );
            let _ = st.record_trace_span(
                trace_id,
                None,
                Some(bundle_id),
                Some(bundle_version),
                Some(run_id),
                seat_id,
                Some("coordinator"),
                Some(&corr_id),
                "runtime",
                "lattice.coordinator.judge",
                "ok",
                Some(0),
                None,
                None,
                None,
                &json!({ "record_id": rid, "action": "escalated_to_orchestrator" }),
            );
            rid
        };

        let (tx, rx) = oneshot::channel();
        self.escalation_waiters
            .lock()
            .unwrap()
            .insert(record_id.clone(), tx);

        self.emit_graph_update(run_id);
        self.emit_event(
            "event.escalation.opened",
            json!({
                "record_id": record_id,
                "run_id": run_id,
                "step_id": step_id,
                "seat_id": seat_id,
                "question": question,
            }),
        );

        tokio::select! {
            ans = rx => {
                self.store.lock().unwrap().update_run_status(run_id, "running", None, None)?;
                self.emit_graph_update(run_id);
                Ok(ans.ok())
            }
            _ = cancel_rx.changed() => {
                self.escalation_waiters.lock().unwrap().remove(&record_id);
                Ok(None)
            }
        }
    }

    fn resolve_transition(
        &self,
        run_id: &str,
        step_id: &str,
        step_def: &Value,
        trigger: &str,
        pending_feedback: &mut Option<String>,
    ) -> Result<String, RuntimeError> {
        let Some(edge) = step_def.get("transitions").and_then(|t| t.get(trigger)) else {
            return Ok(if trigger == "on_pass" {
                "$complete".to_string()
            } else {
                "$escalate".to_string()
            });
        };

        if let Some(target) = edge.as_str() {
            return Ok(target.to_string());
        }

        let target = edge["target"].as_str().unwrap_or("$escalate");
        let (iters, max_iters, on_ex) = self
            .store
            .lock()
            .unwrap()
            .increment_cycle_counter(run_id, step_id, trigger, target)?;
        if iters <= max_iters {
            Ok(target.to_string())
        } else {
            *pending_feedback = Some(format!(
                "Cycle guard exhausted on {step_id}.{trigger} -> {target} ({iters}/{max_iters}); routing to {on_ex}"
            ));
            Ok(on_ex)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_outputs(
        &self,
        run_id: &str,
        step_id: &str,
        branch_id: &str,
        step_def: &Value,
        assistant_text: &str,
        emitted: &Map<String, Value>,
        cwd: &Path,
        base_sha: &str,
        artifacts_dir: &Path,
        turn_started_at: std::time::SystemTime,
        outs: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        for (k, v) in emitted {
            outs.insert(k.clone(), v.clone());
        }
        let step_key = if branch_id.is_empty() {
            step_id.to_string()
        } else {
            format!("{step_id}.{branch_id}")
        };
        if let Some(declared) = step_def.get("outputs").and_then(|v| v.as_object()) {
            for (out_name, spec) in declared {
                if outs.contains_key(out_name) {
                    continue;
                }
                match spec["type"].as_str().unwrap_or("string") {
                    "artifact_ref" => {
                        const MAX_ARTIFACT_BYTES: u64 = 16 * 1024 * 1024;
                        let file_name = if branch_id.is_empty() {
                            format!("{step_id}-{out_name}.md")
                        } else {
                            format!("{step_id}-{branch_id}-{out_name}.md")
                        };
                        let safe_file_name = !file_name.is_empty()
                            && !file_name.contains('/')
                            && !file_name.contains('\\')
                            && !file_name.contains("..")
                            && !file_name.bytes().any(|b| b < 0x20 || b == 0x7f);
                        let read_safe_artifact = |p: &Path| -> Option<Vec<u8>> {
                            use std::io::Read;
                            let meta = fs::symlink_metadata(p).ok()?;
                            if meta.file_type().is_symlink()
                                || !meta.is_file()
                                || meta.len() > MAX_ARTIFACT_BYTES
                            {
                                return None;
                            }
                            let f = lattice_core::platform::open_read_no_follow(p).ok()?;
                            let mut buf = Vec::new();
                            let mut limited = f.take(MAX_ARTIFACT_BYTES + 1);
                            limited.read_to_end(&mut buf).ok()?;
                            if buf.len() as u64 > MAX_ARTIFACT_BYTES {
                                return None;
                            }
                            Some(buf)
                        };
                        let existing_candidate = artifacts_dir.join(&file_name);
                        let written_this_turn = safe_file_name
                            && fs::symlink_metadata(&existing_candidate)
                                .ok()
                                .and_then(|m| {
                                    if m.file_type().is_symlink()
                                        || !m.is_file()
                                        || m.len() == 0
                                        || m.len() > MAX_ARTIFACT_BYTES
                                    {
                                        return None;
                                    }
                                    m.modified().ok().map(|mt| mt >= turn_started_at)
                                })
                                .unwrap_or(false);
                        let bytes = if written_this_turn {
                            read_safe_artifact(&existing_candidate).unwrap_or_default()
                        } else if !assistant_text.trim().is_empty() {
                            format!("# Output: {step_key}.{out_name}\n\n{assistant_text}\n")
                                .into_bytes()
                        } else if safe_file_name {
                            read_safe_artifact(&existing_candidate).unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        if !bytes.is_empty() {
                            let art = self.store.lock().unwrap().write_artifact(
                                run_id,
                                Some(&step_key),
                                &file_name,
                                "text/markdown",
                                &bytes,
                            )?;
                            outs.insert(out_name.clone(), Value::String(art.uri));
                        }
                    }
                    "git_commit_or_patch" => {
                        if let Some(cref) = inspect_change_ref(cwd, base_sha, artifacts_dir) {
                            outs.insert(out_name.clone(), Value::String(cref));
                        }
                    }
                    _ => {
                        outs.insert(
                            out_name.clone(),
                            Value::String(assistant_text.to_string()),
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

fn interpolate_template(
    template: &str,
    run_id: &str,
    inputs: &Value,
    artifacts_dir: &Path,
    step_outputs: &HashMap<String, Value>,
) -> String {
    let mut out = template
        .replace("${run.id}", run_id)
        .replace("${run.artifacts_dir}", &artifacts_dir.display().to_string());

    if let Some(map) = inputs.as_object() {
        for (k, v) in map {
            let token = format!("${{inputs.{k}}}");
            let val = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out = out.replace(&token, &val);
        }
    }
    for (k, v) in step_outputs {
        let token = format!("${{{k}}}");
        let val = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out = out.replace(&token, &val);
    }
    out
}

fn resolve_bundle_outputs(
    doc: &Value,
    run_id: &str,
    inputs: &Value,
    artifacts_dir: &Path,
    step_outputs: &HashMap<String, Value>,
) -> Value {
    let mut resolved = Map::new();
    if let Some(declared) = doc.get("outputs").and_then(|v| v.as_object()) {
        for (k, spec) in declared {
            if let Some(from) = spec.get("from").and_then(|v| v.as_str()) {
                let val = interpolate_template(from, run_id, inputs, artifacts_dir, step_outputs);
                resolved.insert(k.clone(), Value::String(val));
            }
        }
    }
    Value::Object(resolved)
}

fn validate_step_outputs(
    step_def: &Value,
    outs: &Map<String, Value>,
    artifacts_dir: &Path,
) -> Result<(), String> {
    let Some(checks) = step_def
        .get("validation")
        .and_then(|v| v.get("checks"))
        .and_then(|v| v.as_array())
    else {
        return Ok(());
    };
    for c in checks {
        let Some(rule) = c.as_str() else {
            continue;
        };
        if let Some(name) = rule.strip_prefix("artifact_non_empty:") {
            let Some(uri) = outs.get(name).and_then(|v| v.as_str()) else {
                return Err(format!("missing required artifact output '{name}'"));
            };
            let fname = uri.rsplit('/').next().unwrap_or("");
            let path = artifacts_dir.join(fname);
            let non_empty = fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false);
            if !non_empty {
                return Err(format!("artifact '{name}' ({uri}) is missing or empty"));
            }
        } else if let Some(name) = rule.strip_prefix("require_git_commit_or_patch:") {
            let valid = outs
                .get(name)
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !valid {
                return Err(format!(
                    "missing required git commit or patch output '{name}'"
                ));
            }
        }
    }
    Ok(())
}
