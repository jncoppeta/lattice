use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lattice_core::utc::UtcDateTime;
use lattice_adapters::{
    ActivityTracker, AdapterInvocation, LATTICE_ORCHESTRATOR_SKILL, build_interactive_pty_command,
    discover_installed_harnesses, run_adapter_turn,
};
use lattice_core::domain::BundleSummary;
use lattice_pty::{PtyManager, PtySpawnSpec};
use lattice_storage::{Storage, StorageError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

pub const ORCHESTRATOR_SEAT_ID: &str = "orchestrator:main";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleSuggestion {
    pub bundle_id: String,
    pub version: String,
    pub name: String,
    pub score: usize,
    pub reason: String,
    pub invocation_criteria: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestratorMessage {
    pub seq: u64,
    pub role: String,
    pub content: String,
    pub harness: String,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
}

struct OrchestratorInner {
    harness: String,
    model: Option<String>,
    status: String, // "idle" | "running_pty" | "bootstrapping" | "ready" | "working" | "error"
    bootstrapped: bool,
    pty_pid: Option<u32>,
    native_session_id: Option<String>,
    cumulative_tokens: Option<(u64, u64)>,
    messages: Vec<OrchestratorMessage>,
    next_seq: u64,
    last_error: Option<String>,
    attempt_counter: u32,
}

/// Persistent daemon-owned Orchestrator Seat running the ACTUAL designated coding harness TUI
/// (`codex` / `opencode` / `mock`) inside a real POSIX PTY (Herdr-style), with full Lattice
/// system instructions (`LATTICE_ORCHESTRATOR_SKILL`) and `LATTICE_ENV=1` CLI access.
#[derive(Clone)]
pub struct OrchestratorSeat {
    inner: Arc<Mutex<OrchestratorInner>>,
    spawn_serial: Arc<Mutex<()>>,
    turn_lock: Arc<AsyncMutex<()>>,
    store: Arc<Mutex<Storage>>,
    pty: PtyManager,
    activity: ActivityTracker,
    runtime_dir: PathBuf,
    cwd: PathBuf,
}

impl OrchestratorSeat {
    pub fn new(
        harness: String,
        store: Arc<Mutex<Storage>>,
        pty: PtyManager,
        activity: ActivityTracker,
        runtime_dir: PathBuf,
        cwd: PathBuf,
    ) -> Self {
        let inner = OrchestratorInner {
            harness,
            model: None,
            status: "idle".to_string(),
            bootstrapped: false,
            pty_pid: None,
            native_session_id: None,
            cumulative_tokens: None,
            messages: Vec::new(),
            next_seq: 1,
            last_error: None,
            attempt_counter: 0,
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
            spawn_serial: Arc::new(Mutex::new(())),
            turn_lock: Arc::new(AsyncMutex::new(())),
            store,
            pty,
            activity,
            runtime_dir,
            cwd,
        }
    }

    pub fn harness(&self) -> String {
        self.inner.lock().unwrap().harness.clone()
    }

    pub fn snapshot(&self) -> Value {
        let st = self.inner.lock().unwrap();
        let pty_alive = self.pty.is_alive(ORCHESTRATOR_SEAT_ID);
        let live_activity = self.activity.get(ORCHESTRATOR_SEAT_ID);
        let recent_tools = self.activity.recent_for_seat(ORCHESTRATOR_SEAT_ID);
        let effective_status = if pty_alive {
            "live_pty"
        } else {
            st.status.as_str()
        };
        let installed_harnesses: Vec<String> = discover_installed_harnesses()
            .into_iter()
            .filter(|h| h.installed)
            .map(|h| h.provider)
            .collect();
        json!({
            "seat_id": ORCHESTRATOR_SEAT_ID,
            "harness": st.harness,
            "model": st.model,
            "status": effective_status,
            "pty_alive": pty_alive,
            "pty_pid": self.pty.pid(ORCHESTRATOR_SEAT_ID).or(st.pty_pid),
            "bootstrapped": st.bootstrapped,
            "native_session_id": st.native_session_id,
            "last_error": st.last_error,
            "installed_harnesses": installed_harnesses,
            "live_activity": live_activity,
            "recent_tools": recent_tools,
            "messages": st.messages,
        })
    }

    /// Launches the ACTUAL interactive coding-harness TUI (`codex`, `opencode`, or `mock` shell)
    /// inside a daemon-owned POSIX PTY (`orchestrator:main`) and immediately passes all
    /// Lattice Orchestrator instructions + live registered bundles.
    pub fn spawn_interactive_pty(&self, cols: u16, rows: u16) -> Result<Value, String> {
        let _serial = self.spawn_serial.lock().unwrap();
        let harness = {
            let st = self.inner.lock().unwrap();
            st.harness.clone()
        };

        // Cleanly stop any previous Orchestrator PTY process before spawning replacement
        self.pty.kill(ORCHESTRATOR_SEAT_ID);

        let initial_prompt = self.build_bootstrap_prompt(None);
        let mut env_map = self.build_orchestrator_env();
        let (mut resolved, orch_model, orch_effort) = {
            let st = self.store.lock().unwrap();
            let settings = st.load_settings().unwrap_or_else(|_| json!({}));
            let om = settings["orchestrator_model"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "default")
                .map(String::from);
            let oe = settings["orchestrator_reasoning_effort"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "default")
                .map(String::from);
            let r = st.resolve_harness(&harness).unwrap_or_else(|_| {
                lattice_core::domain::resolve_harness_profile(&harness, &[], &[])
            });
            (r, om, oe)
        };
        if let Some(ref m) = orch_model {
            resolved.model = Some(m.clone());
        }
        if let Some(ref e) = orch_effort {
            resolved.reasoning_effort = Some(e.clone());
        }
        {
            let mut st = self.inner.lock().unwrap();
            st.model = resolved.model.clone();
        }

        let pty_cmd = build_interactive_pty_command(
            &resolved,
            &self.cwd,
            Some(&initial_prompt),
            None,
            true,
            Some(&self.runtime_dir),
        )?;
        for (k, v) in pty_cmd.env_set {
            env_map.insert(k, v);
        }

        let spec = PtySpawnSpec {
            seat_id: ORCHESTRATOR_SEAT_ID.to_string(),
            program: pty_cmd.program,
            args: pty_cmd.args,
            cwd: self.cwd.clone(),
            cols: cols.max(40),
            rows: rows.max(12),
            env: env_map,
            env_remove: pty_cmd.env_remove,
            sandbox: None,
        };

        match self.pty.spawn(spec) {
            Ok(pid) => {
                let mut st = self.inner.lock().unwrap();
                st.status = "live_pty".to_string();
                st.bootstrapped = true;
                st.pty_pid = pid;
                st.last_error = None;
                Ok(json!({
                    "seat_id": ORCHESTRATOR_SEAT_ID,
                    "harness": harness,
                    "pid": pid,
                    "pty_alive": true,
                }))
            }
            Err(e) => {
                let msg = e.to_string();
                let mut st = self.inner.lock().unwrap();
                st.status = "error".to_string();
                st.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Ensures the interactive Orchestrator PTY is running (idempotent).
    pub fn spawn_bootstrap(&self) {
        if self.pty.is_alive(ORCHESTRATOR_SEAT_ID) {
            return;
        }
        let _ = self.spawn_interactive_pty(120, 34);
    }

    /// Sends a message to the Orchestrator Seat (writes directly to live interactive PTY if alive,
    /// or runs a headless harness turn if invoked without a live PTY).
    pub fn send_user_message(&self, text: String) -> Value {
        if self.pty.is_alive(ORCHESTRATOR_SEAT_ID) {
            let _ = self
                .pty
                .write_input(ORCHESTRATOR_SEAT_ID, format!("{text}\r").as_bytes());
            let mut st = self.inner.lock().unwrap();
            let h = st.harness.clone();
            let seq = push_msg(&mut st, "user", text, &h, None, None, None);
            return json!({
                "accepted": true,
                "mode": "live_pty",
                "seq": seq,
                "seat_id": ORCHESTRATOR_SEAT_ID,
            });
        }

        let seq = {
            let mut st = self.inner.lock().unwrap();
            let h = st.harness.clone();
            let seq = push_msg(&mut st, "user", text.clone(), &h, None, None, None);
            st.status = "working".to_string();
            st.last_error = None;
            seq
        };

        let orch = self.clone();
        tokio::spawn(async move {
            let _guard = orch.turn_lock.lock().await;
            let needs_system_primer = {
                let st = orch.inner.lock().unwrap();
                st.native_session_id.is_none()
            };
            let prompt = if needs_system_primer {
                orch.build_bootstrap_prompt(Some(&text))
            } else {
                format!(
                    "User message:\n{text}\n\n(Remember: you are the Lattice Orchestrator Seat with LATTICE_ENV=1 and the `lattice` CLI on PATH.)"
                )
            };
            orch.execute_headless_turn(prompt).await;
        });

        json!({
            "accepted": true,
            "mode": "headless",
            "seq": seq,
            "seat_id": ORCHESTRATOR_SEAT_ID,
        })
    }

    /// Fast non-blocking harness update (<1ms): updates target harness state and terminates
    /// any previous Orchestrator PTY process so the caller can spawn the replacement off-thread.
    pub fn prepare_harness_switch(&self, new_harness: &str) -> String {
        let prev = {
            let mut st = self.inner.lock().unwrap();
            let prev = st.harness.clone();
            st.harness = new_harness.to_string();
            st.native_session_id = None;
            st.cumulative_tokens = None;
            st.bootstrapped = false;
            st.pty_pid = None;
            st.status = "starting".to_string();
            st.last_error = None;
            prev
        };
        self.pty.kill(ORCHESTRATOR_SEAT_ID);
        prev
    }

    /// Switches the coding harness powering the Orchestrator Seat (`codex` | `opencode` | `mock`)
    /// and optionally relaunches its live interactive PTY immediately.
    pub fn switch_harness(&self, new_harness: &str, restart_pty: bool) -> Value {
        let prev = self.prepare_harness_switch(new_harness);
        let pty_res = if restart_pty {
            self.spawn_interactive_pty(120, 34).ok()
        } else {
            None
        };
        json!({
            "seat_id": ORCHESTRATOR_SEAT_ID,
            "from_harness": prev,
            "to_harness": new_harness,
            "pty": pty_res,
        })
    }

    fn build_bootstrap_prompt(&self, initial_user_request: Option<&str>) -> String {
        let (bundles_res, default_bundle) = {
            let st = self.store.lock().unwrap();
            (
                st.list_bundles(),
                st.get_default_bundle().ok().flatten(),
            )
        };
        let bundles_summary = match bundles_res {
            Ok(list) if !list.is_empty() => list
                .iter()
                .map(|b| {
                    let def_tag = if default_bundle.as_deref() == Some(b.bundle_id.as_str()) {
                        " [DEFAULT]"
                    } else {
                        ""
                    };
                    format!(
                        "- {}@{} ({}){} — {} [tags: {}]",
                        b.bundle_id,
                        b.version,
                        b.name,
                        def_tag,
                        b.invocation_criteria.trim(),
                        b.tags.join(", ")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => "(No Agent Bundles registered yet; import one with `lattice bundle import <file-or-url>` or register YAML with `lattice bundle register <file>`.)".to_string(),
        };

        let def_line = default_bundle
            .as_deref()
            .unwrap_or("(none set — use `lattice bundle set-default <bundle_id>`)");
        let env_block = format!(
            "## Live Session Context\n- LATTICE_ENV=1\n- LATTICE_ROLE=orchestrator\n- LATTICE_SEAT_ID={ORCHESTRATOR_SEAT_ID}\n- LATTICE_RUNTIME_DIR={}\n- Working Directory: {}\n- Default Bundle: {def_line}\n\n## Currently Registered Agent Bundles\n{bundles_summary}",
            self.runtime_dir.display(),
            self.cwd.display(),
        );

        match initial_user_request {
            Some(req) => format!(
                "{LATTICE_ORCHESTRATOR_SKILL}\n\n{env_block}\n\n## Immediate User Request\n{req}"
            ),
            None => format!(
                "You are the Lattice Orchestrator Seat (LATTICE_ENV=1, LATTICE_SEAT_ID={ORCHESTRATOR_SEAT_ID}, cwd={}). Run `lattice --skill` and `lattice bundle list` to load your operating manual and registered Agent Bundles, then briefly confirm you are ready and wait for my instructions. Do not start any Bundle Run yet.",
                self.cwd.display()
            ),
        }
    }

    pub fn build_orchestrator_env(&self) -> HashMap<String, String> {
        let mut env_map = HashMap::new();
        env_map.insert("LATTICE_ENV".into(), "1".into());
        env_map.insert("LATTICE_ROLE".into(), "orchestrator".into());
        env_map.insert("LATTICE_SEAT_ID".into(), ORCHESTRATOR_SEAT_ID.into());
        env_map.insert(
            "LATTICE_RUNTIME_DIR".into(),
            self.runtime_dir.display().to_string(),
        );
        if let Ok(raw_mcp) = std::fs::read_to_string(self.runtime_dir.join("mcp.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&raw_mcp)
            && let Some(url) = v["url"].as_str().map(str::trim).filter(|s| !s.is_empty())
        {
            let sep = if url.contains('?') { '&' } else { '?' };
            env_map.insert(
                "LATTICE_MCP_URL".into(),
                format!("{url}{sep}mode=orchestrator&seat={ORCHESTRATOR_SEAT_ID}"),
            );
        }
        env_map.insert("SHELL".into(), lattice_core::default_bash_path().into());

        let mut path_parts = Vec::new();
        if let Ok(exe) = env::current_exe()
            && let Some(dir) = exe.parent()
        {
            path_parts.push(dir.display().to_string());
        }
        if let Ok(cur_path) = env::var("PATH")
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
            env_map.insert("PATH".into(), path_parts.join(sep));
        }
        env_map
    }

    async fn execute_headless_turn(&self, prompt: String) {
        let (harness, model, resume_sid, prev_cum, attempt) = {
            let mut st = self.inner.lock().unwrap();
            st.attempt_counter += 1;
            st.status = "working".to_string();
            (
                st.harness.clone(),
                st.model.clone(),
                st.native_session_id.clone(),
                st.cumulative_tokens,
                st.attempt_counter,
            )
        };

        let artifacts_dir = self
            .store
            .lock()
            .unwrap()
            .data_dir()
            .join("runs")
            .join("orchestrator")
            .join("artifacts");

        let (resolved, orch_model, orch_effort) = {
            let st = self.store.lock().unwrap();
            let settings = st.load_settings().unwrap_or_else(|_| json!({}));
            let om = settings["orchestrator_model"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "default")
                .map(String::from);
            let oe = settings["orchestrator_reasoning_effort"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "default")
                .map(String::from);
            (st.resolve_harness(&harness).ok(), om, oe)
        };
        let inv = AdapterInvocation {
            run_id: "orchestrator".to_string(),
            step_id: "chat".to_string(),
            role: "orchestrator".to_string(),
            seat_id: ORCHESTRATOR_SEAT_ID.to_string(),
            instance_id: format!("orch_turn_{attempt}"),
            harness: harness.clone(),
            model: orch_model.or(model),
            reasoning_effort: orch_effort,
            prompt,
            cwd: self.cwd.clone(),
            artifacts_dir,
            workspace_mode: "shared_read_only".to_string(),
            resume_session_id: resume_sid,
            previous_cumulative_tokens: prev_cum,
            attempt_index: attempt,
            extra_env: self.build_orchestrator_env(),
            is_orchestrator: true,
            activity: Some(self.activity.clone()),
            resolved_harness: resolved,
            sandbox: None,
        };

        match run_adapter_turn(&inv, &self.pty).await {
            Ok(turn) => {
                let mut st = self.inner.lock().unwrap();
                if turn.native_session_id.is_some() {
                    st.native_session_id = turn.native_session_id;
                }
                if turn.cumulative_tokens.is_some() {
                    st.cumulative_tokens = turn.cumulative_tokens;
                }
                st.bootstrapped = true;
                st.status = "ready".to_string();
                st.last_error = None;
                push_msg(
                    &mut st,
                    "assistant",
                    turn.assistant_text,
                    &harness,
                    Some(turn.metrics.latency_ms),
                    turn.metrics.input_tokens,
                    turn.metrics.output_tokens,
                );
            }
            Err(e) => {
                let msg = e.to_string();
                let mut st = self.inner.lock().unwrap();
                st.status = "error".to_string();
                st.last_error = Some(msg.clone());
                push_msg(&mut st, "error", msg, &harness, None, None, None);
            }
        }
    }
}

fn push_msg(
    st: &mut OrchestratorInner,
    role: &str,
    content: String,
    harness: &str,
    latency_ms: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
) -> u64 {
    let seq = st.next_seq;
    st.next_seq += 1;
    st.messages.push(OrchestratorMessage {
        seq,
        role: role.to_string(),
        content,
        harness: harness.to_string(),
        timestamp: UtcDateTime::now().to_rfc3339(),
        latency_ms,
        input_tokens,
        output_tokens,
    });
    if st.messages.len() > 100 {
        let excess = st.messages.len() - 100;
        st.messages.drain(0..excess);
    }
    seq
}

/// Deterministic keyword-based Orchestrator discovery helper (`CON-05`, `ADR-0005`).
pub fn suggest_bundles(
    store: &Storage,
    request: &str,
) -> Result<Vec<BundleSuggestion>, StorageError> {
    let bundles = store.list_bundles()?;
    let tokens: Vec<String> = request
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| w.len() >= 3)
        .map(String::from)
        .collect();

    let mut seen = std::collections::HashSet::new();
    let latest: Vec<BundleSummary> = bundles
        .into_iter()
        .filter(|b| seen.insert(b.bundle_id.clone()))
        .collect();

    let mut scored: Vec<BundleSuggestion> = latest
        .into_iter()
        .map(|b| {
            let haystack = format!(
                "{} {} {} {} {}",
                b.bundle_id,
                b.name,
                b.description,
                b.invocation_criteria,
                b.tags.join(" ")
            )
            .to_lowercase();

            let mut matched = Vec::new();
            let mut score = 0usize;
            for tok in &tokens {
                if b.tags.iter().any(|t| t.to_lowercase() == *tok) {
                    score += 4;
                    matched.push(tok.clone());
                } else if haystack.contains(tok) {
                    score += 2;
                    matched.push(tok.clone());
                }
            }
            matched.sort();
            matched.dedup();

            let reason = if matched.is_empty() {
                "Registered Agent Bundle (no direct keyword match)".to_string()
            } else {
                format!("Matched terms: {}", matched.join(", "))
            };

            BundleSuggestion {
                bundle_id: b.bundle_id,
                version: b.version,
                name: b.name,
                score,
                reason,
                invocation_criteria: b.invocation_criteria,
                tags: b.tags,
            }
        })
        .collect();

    scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.bundle_id.cmp(&b.bundle_id)));
    Ok(scored)
}
