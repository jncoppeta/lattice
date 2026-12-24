use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn now_rfc3339() -> String {
    lattice_core::utc::UtcDateTime::now().to_rfc3339()
}
use lattice_core::domain::{
    FidelityTier, LiveActivity, ResolvedHarnessConfig, resolve_harness_profile,
};
use lattice_pty::{PtyManager, PtySpawnSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Authoritative Lattice Orchestrator Skill injected into the Orchestrator coding harness
/// (`codex` / `opencode` / `claude` / `agy` / `grok` / `cursor-agent` / any installed harness)
/// at daemon bootstrap and accessible via `lattice --skill` (Herdr-style).
pub const LATTICE_ORCHESTRATOR_SKILL: &str = r#"---
name: lattice-orchestrator
description: "Operate as the Lattice Orchestrator Seat inside a lattice-managed session. Discover and launch registered Agent Bundles, monitor live Bundle Graphs, inspect Seat outputs and artifacts, and resolve escalations via the `lattice` CLI. Requires LATTICE_ENV=1."
---

# Lattice Orchestrator Operating Manual

You are the **Orchestrator Seat** (`orchestrator:main`) for this live **Lattice** session.
Lattice is a local-first multi-agent orchestration framework where **Agent Bundles** define structured, versioned, multi-step agent graphs executed by the authoritative `lattice daemon`.

## Environment & Authority Verification

Verify that you are running inside a Lattice-managed Orchestrator Seat:

```bash
test "${LATTICE_ENV:-}" = 1
```

Your environment already sets `LATTICE_RUNTIME_DIR` and places the `lattice` CLI on `PATH`.
All `lattice` commands communicate with the live `lattice daemon` over its local Unix socket (`control.sock`) and return JSON by default (pass `--json` when you need raw JSON for graph/ask output).

## Core Operating Rules (Lattice Invariants)

1. **Delegate via Registered Agent Bundles & Default Bundle (`CON-05`):**
   - Do NOT ad-hoc edit user repositories yourself when a registered Agent Bundle fits the user's goal, unless the user explicitly asks you to act directly.
   - Discover available Agent Bundles first with `lattice bundle list` (which marks `is_default: true` on the active default bundle) and `lattice bundle show <bundle_id>` to inspect required `inputs`, `roles`, and `graph`.
   - **Default Bundle:** When the user delegates a task without naming a specific bundle, omit `<bundle_id>` in `lattice run start --input key=value ...` (it automatically invokes the configured default bundle; check with `lattice bundle get-default` or configure with `lattice bundle set-default <bundle_id>`).
   - Launch work with `lattice run start [bundle_id] --input key=value --input task_label="<1-2 word label>" ...` (always include a crisp 1-2 word `task_label` like `"LiteLLM Gateway"` or `"Auth Fix"` for sidebar display; pass `--harness mock` ONLY if the user explicitly asks for an offline mock/demo run; otherwise omit `--harness` or use the requested harness profile).
2. **Respect Isolated Git Worktrees (`ADR-0016`, `AT-05`):**
   - Code-modifying Agent Bundles run inside isolated Git worktrees on `lattice/<run_id>/<seat_id>` branches.
   - Never merge, reset, or force-push branches into the user's checked-out branch without explicit user approval.
3. **Do NOT Monitor Running Bundles — Bundle Coordinators Are the Mediation Layer (`CON-06`):**
   - **Never poll, sleep-loop, or continuously monitor running bundles yourself.**
   - Every Bundle Run automatically spins up its own dedicated **Bundle Coordinator Seat** (`<run_id>:coordinator`) which actively watches execution, mediates worker questions and rejection cycles per `escalation_policy`, and inspects step progress.
   - As soon as you delegate work via `lattice run start`, report the `run_id` and bundle name and **immediately return control to the user**.
   - Only inspect a run (`lattice run get` / `graph` / `artifacts` / `artifact-read` / `seat list`) when the user explicitly asks for status or results, OR when a Coordinator bubbles an escalation up to you.
   - Never fabricate cost, token, or verification numbers. Unknown metrics are explicitly `null`/`unknown`.
4. **Escalations & Human-in-the-Loop (`AT-06`):**
   - Coordinators handle routine execution mediation autonomously; they escalate upward ONLY when `escalation_policy` requires Orchestrator or human input.
   - When an escalation reaches you (`lattice escalation list`), answer routine clarifications that follow from the user's instructions using `lattice escalation respond <record_id> "<answer>"`, or surface ambiguous product/approval decisions promptly to the user.
5. **Cross-Harness Seat Swaps, Sharing & Full CLI Management (`AT-04`, `AT-09`):**
   - Import/share bundles via `lattice bundle import <file|dir|url|-> [--set-default]` and `lattice bundle export <bundle_id> [--out <file>]`.
   - Manage catalog bundles (`rename`, `delete`, `clear`, `set-default`, `clear-default`), runs (`cancel`, `delete`), seats (`swap`, `takeover`), and settings (`lattice settings get/set`) directly via CLI.
   - Run native offline evaluation on local traces via `lattice eval run <bundle_id>`.

## Essential CLI Reference

```bash
# Manage & share Agent Bundles in the local catalog
lattice bundle list
lattice bundle show <bundle_id>
lattice bundle validate <file.yaml>
lattice bundle import <file|dir|https://url|-> [--name "<label>"] [--set-default]
lattice bundle export <bundle_id> [--out <file.yaml>]
lattice bundle rename <bundle_id> "<new name>"
lattice bundle delete <bundle_id> [--version <ver>] [--force]
lattice bundle clear [--force]
lattice bundle set-default <bundle_id>
lattice bundle get-default
lattice bundle clear-default
lattice ask "<user goal>"

# Start, inspect, cancel, and delete pinned Bundle Runs
lattice run start [bundle_id] --input repo=<path> --input requirements="<task>"
lattice run list
lattice run get <run_id>
lattice run graph <run_id>
lattice run artifacts <run_id>
lattice run artifact-read <run_id> <name>
lattice run cancel <run_id>
lattice run delete <run_id>

# Inspect Seats, live tool activity, transcripts, FTS5 search, and cross-harness swap
lattice seat list <run_id>
lattice seat get <seat_id>
lattice seat activity <seat_id>
lattice seat transcript <seat_id>
lattice seat search "<keyword>"
lattice seat swap <seat_id> --to <codex|opencode>
lattice seat takeover <seat_id>

# Handle Coordinator escalations, approvals, traces, evaluation, and settings
lattice escalation list
lattice escalation respond <record_id> "<answer>"
lattice approval list
lattice approval resolve <record_id> --decision approved
lattice metrics [--bundle <bundle_id>] [--run <run_id>]
lattice memory list [--scope global|bundle|repo] [--kind episodic|semantic|procedural]
lattice memory search "<query>" [--kind episodic|semantic|procedural]
lattice memory add --scope <global|bundle|repo> [--scope-key <id>] --kind <episodic|semantic|procedural> --title "<title>" --content "<memory>"
lattice run finish-step <run_id> <step_id> [--note "<summary>"]
lattice schedule list
lattice schedule add --name "Nightly Hotwash" --bundle lattice.hotwash --cron "0 2 * * *" [--enable] [--enable-scheduler]
lattice trace list --run <run_id>
lattice eval run <bundle_id>
lattice settings get
lattice settings set --default-bundle <bundle_id> --theme <id> --worker-harness <h>
lattice endpoint list
lattice endpoint add <id> --base-url <url> [--wire-api responses|chat|anthropic|opencode] [--api-key-env <ENV_VAR>]
lattice endpoint delete <id>
lattice harness list
lattice harness detect
lattice harness add <name> --provider <codex|opencode|claude|agy|grok|cursor-agent|gemini|amp|aider|goose|mock> [--auth subscription|endpoint] [--endpoint <id>] [--model <m>] [--native-profile <p>]
lattice harness delete <name>
lattice orchestrator status
lattice orchestrator harnesses
lattice orchestrator switch <profile_name>
lattice orchestrator restart
lattice doctor
# Peer-to-Peer Multi-Agent Communication Across Tabs & Workspaces (Zero Target IDs Needed!)
# Lattice automatically detects your calling pane and excludes yourself on fuzzy targets.
lattice agents                         # List all live coding agents across tabs/workspaces (--all includes shells)
lattice whoami                         # See your own target & available peer agents
lattice find [query]                   # Fuzzy-find agents by harness, tab name, workspace, cwd, or `other`
lattice ask <agent> "<question>"       # Ask codex/opencode/claude/grok/other/tab-name & get clean reply
lattice tell <agent> "<message>"       # Async message (auto-stamps sender & `lattice reply` hint)
lattice reply "<answer>"               # Instant <1ms reply back to whoever last messaged you
lattice inbox [--clear]                # Read messages sent to your pane
lattice agent open <codex|opencode|claude|grok|agy> [--name "<tab>"] [--wait-ready]
```

Keep responses concise, direct, and grounded in verified CLI output.
"#;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("unsupported harness '{0}'")]
    UnsupportedHarness(String),
    #[error("process spawn/io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("adapter execution failed (exit={code:?}): {message}")]
    ExecutionFailed { code: Option<i32>, message: String },
}

/// Thread-safe live tool-call activity tracker powering real-time animated graph nodes
/// and Orchestrator live tool-call indicators.
#[derive(Debug, Clone, Default)]
pub struct ActivityTracker {
    current: Arc<Mutex<HashMap<String, LiveActivity>>>,
    history: Arc<Mutex<HashMap<String, Vec<LiveActivity>>>>,
}

impl ActivityTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, seat_id: &str, phase: &str, tool_kind: &str, tool_detail: impl Into<String>) {
        let mut cur = self.current.lock().unwrap();
        let next_seq = cur.get(seat_id).map(|a| a.tool_seq + 1).unwrap_or(1);
        let detail_raw = tool_detail.into();
        let detail: String = detail_raw.chars().take(120).collect();
        let act = LiveActivity {
            seat_id: seat_id.to_string(),
            phase: phase.to_string(),
            tool_kind: tool_kind.to_string(),
            tool_detail: detail,
            tool_seq: next_seq,
            updated_at: now_rfc3339(),
        };
        cur.insert(seat_id.to_string(), act.clone());
        drop(cur);

        let mut hist = self.history.lock().unwrap();
        let list = hist.entry(seat_id.to_string()).or_default();
        list.push(act);
        if list.len() > 24 {
            let excess = list.len() - 24;
            list.drain(0..excess);
        }
    }

    pub fn clear_seat(&self, seat_id: &str) {
        self.current.lock().unwrap().remove(seat_id);
    }

    pub fn get(&self, seat_id: &str) -> Option<LiveActivity> {
        self.current.lock().unwrap().get(seat_id).cloned()
    }

    pub fn recent_for_seat(&self, seat_id: &str) -> Vec<LiveActivity> {
        self.history
            .lock()
            .unwrap()
            .get(seat_id)
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnMetrics {
    pub latency_ms: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tool_breakdown: HashMap<String, u64>,
    /// Strictly `None` (`unknown`) when harness does not report cost (`CONV-02`).
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterOutcome {
    Passed,
    Rejected { feedback: String },
    ClarificationNeeded { question: String },
    Failed { reason: String },
}

#[derive(Debug, Clone)]
pub struct AdapterTurnResult {
    pub outcome: AdapterOutcome,
    pub assistant_text: String,
    pub native_session_id: Option<String>,
    pub metrics: TurnMetrics,
    /// Cumulative tokens reported by harnesses like Codex so subsequent turns compute exact deltas.
    pub cumulative_tokens: Option<(u64, u64)>,
    pub warnings: Vec<String>,
    /// Files or git commits emitted by the step.
    pub emitted_outputs: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct AdapterInvocation {
    pub run_id: String,
    pub step_id: String,
    pub role: String,
    pub seat_id: String,
    pub instance_id: String,
    pub harness: String,
    pub model: Option<String>,
    /// Optional deterministic reasoning effort (`low` | `medium` | `high` | `xhigh`).
    pub reasoning_effort: Option<String>,
    pub prompt: String,
    pub cwd: PathBuf,
    pub artifacts_dir: PathBuf,
    pub workspace_mode: String,
    pub resume_session_id: Option<String>,
    pub previous_cumulative_tokens: Option<(u64, u64)>,
    pub attempt_index: u32,
    /// Explicit environment additions (e.g., Orchestrator LATTICE_ENV / LATTICE_RUNTIME_DIR / PATH).
    pub extra_env: HashMap<String, String>,
    /// True only for the daemon-managed top-level Orchestrator Seat (allows CLI control access).
    pub is_orchestrator: bool,
    /// Optional real-time per-tool-call activity tracker.
    pub activity: Option<ActivityTracker>,
    /// Fully resolved harness profile (provider + subscription/endpoint + model + native profile).
    pub resolved_harness: Option<ResolvedHarnessConfig>,
    /// Optional native OS sandbox policy enforced on non-orchestrator worker launches (ADR-0016/0025).
    pub sandbox: Option<lattice_sandbox::SandboxPolicy>,
}

/// Command specification returned by `build_interactive_pty_command` for launching
/// a live interactive coding harness TUI inside a daemon-owned POSIX PTY.
#[derive(Debug, Clone)]
pub struct InteractivePtyCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env_set: HashMap<String, String>,
    pub env_remove: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedHarness {
    pub provider: String,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    pub supports_orchestrator: bool,
    pub supports_interactive_pty: bool,
    pub supports_headless: bool,
    pub supports_json_metrics: bool,
    pub supports_resume: bool,
}

/// Locate an executable binary on `PATH` plus common user install locations (`~/.local/bin`,
/// `~/.cargo/bin`, `/opt/homebrew/bin`, `/opt/homebrew/sbin`, `/usr/local/bin`, `~/.grok/bin`, `/usr/bin`).
pub fn find_harness_binary(bin: &str) -> Option<PathBuf> {
    let trimmed = bin.trim();
    if trimmed.is_empty() {
        return None;
    }
    let direct = Path::new(trimmed);
    if direct.components().count() > 1 {
        return if direct.is_file() {
            Some(direct.to_path_buf())
        } else {
            None
        };
    }

    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(path_var) = std::env::var("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    if let Some(h) = lattice_core::platform::home_dir() {
        search_dirs.push(h.join(".local/bin"));
        search_dirs.push(h.join(".cargo/bin"));
        search_dirs.push(h.join(".grok/bin"));
        search_dirs.push(h.join(".bun/bin"));
    }
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.trim().is_empty()
    {
        search_dirs.push(PathBuf::from(appdata.trim()).join("npm"));
    }
    #[cfg(not(windows))]
    {
        search_dirs.push(PathBuf::from("/opt/homebrew/bin"));
        search_dirs.push(PathBuf::from("/opt/homebrew/sbin"));
        search_dirs.push(PathBuf::from("/usr/local/bin"));
        search_dirs.push(PathBuf::from("/usr/bin"));
    }

    for dir in search_dirs {
        let candidate = dir.join(trimmed);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(&candidate)
                    && (meta.permissions().mode() & 0o111) != 0
                {
                    return Some(candidate);
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
        #[cfg(windows)]
        if Path::new(trimmed).extension().is_none() {
            for ext in [".exe", ".cmd", ".bat", ".com"] {
                let win_cand = dir.join(format!("{trimmed}{ext}"));
                if win_cand.is_file() {
                    return Some(win_cand);
                }
            }
        }
    }
    None
}

fn resolve_harness_program_path(bin: &str) -> PathBuf {
    find_harness_binary(bin).unwrap_or_else(|| PathBuf::from(bin))
}

fn resolve_harness_program_str(bin: &str) -> String {
    resolve_harness_program_path(bin).display().to_string()
}

static DISCOVERED_HARNESSES_CACHE: OnceLock<Mutex<Option<(Instant, Vec<DetectedHarness>)>>> =
    OnceLock::new();
const HARNESS_DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(15);

/// Discover all coding/AI agent harnesses installed on this machine along with their
/// Orchestrator, PTY, headless, JSON-metrics, and session-resume capabilities.
/// Cached in-process for 15 seconds to avoid synchronously `stat()`-ing all `$PATH` directories
/// on repeated `system.info` calls.
pub fn discover_installed_harnesses() -> Vec<DetectedHarness> {
    let cache = DISCOVERED_HARNESSES_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ts, ref cached)) = *guard
        && ts.elapsed() < HARNESS_DISCOVERY_CACHE_TTL
    {
        return cached.clone();
    }

    const SPECS: &[(&str, bool, bool)] = &[
        // (provider, supports_json_metrics, supports_resume)
        ("codex", true, true),
        ("opencode", true, true),
        ("claude", true, true),
        ("agy", true, true),
        ("grok", true, true),
        ("cursor-agent", true, true),
        ("gemini", false, false),
        ("amp", false, false),
        ("aider", false, false),
        ("goose", false, false),
        ("mock", true, true),
    ];

    let detected: Vec<DetectedHarness> = SPECS
        .iter()
        .map(|(provider, json_metrics, resume)| {
            if *provider == "mock" {
                return DetectedHarness {
                    provider: "mock".to_string(),
                    installed: true,
                    binary_path: Some("builtin".to_string()),
                    supports_orchestrator: true,
                    supports_interactive_pty: true,
                    supports_headless: true,
                    supports_json_metrics: true,
                    supports_resume: true,
                };
            }
            let found = find_harness_binary(provider);
            DetectedHarness {
                provider: (*provider).to_string(),
                installed: found.is_some(),
                binary_path: found.map(|p| p.display().to_string()),
                supports_orchestrator: true,
                supports_interactive_pty: true,
                supports_headless: true,
                supports_json_metrics: *json_metrics,
                supports_resume: *resume,
            }
        })
        .collect();

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), detected.clone()));
    }
    detected
}

/// Choose the best installed default Orchestrator harness on this host (prefers `codex`, then
/// `opencode`, `claude`, `agy`, `grok`, `cursor-agent`, falling back to `mock`).
pub fn default_installed_orchestrator_harness() -> String {
    let detected = discover_installed_harnesses();
    for pref in ["codex", "opencode", "claude", "agy", "grok", "cursor-agent", "gemini"] {
        if detected.iter().any(|h| h.provider == pref && h.installed) {
            return pref.to_string();
        }
    }
    "mock".to_string()
}

/// Discovered model & reasoning-effort capabilities for a specific Harness Profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileModelOption {
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileCatalog {
    pub profile: String,
    pub provider: String,
    pub auth_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub default_efforts: Vec<String>,
    pub models: Vec<ProfileModelOption>,
}

fn codex_home_dir() -> PathBuf {
    if let Ok(ch) = std::env::var("CODEX_HOME")
        && !ch.trim().is_empty()
    {
        return PathBuf::from(ch);
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".codex");
    }
    PathBuf::from(".codex")
}

fn parse_simple_toml_string_key(raw: &str, key: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.split_once('=')
            && lhs.trim() == key
        {
            let val = rhs.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn parse_codex_models_json(path: &Path, require_list_visibility: bool) -> Vec<ProfileModelOption> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = parsed["models"].as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for m in arr {
        let Some(slug) = m["slug"].as_str() else {
            continue;
        };
        if require_list_visibility && m["visibility"].as_str() == Some("hide") {
            continue;
        }
        let efforts: Vec<String> = m["supported_reasoning_levels"]
            .as_array()
            .map(|lvls| {
                lvls.iter()
                    .filter_map(|x| x["effort"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        out.push(ProfileModelOption {
            slug: slug.to_string(),
            display_name: m["display_name"].as_str().map(String::from),
            efforts,
            default_effort: m["default_reasoning_level"].as_str().map(String::from),
        });
    }
    out
}

const SENSITIVE_DAEMON_ENV_VARS: &[&str] = &[
    "LATTICE_VAULT_MASTER_KEY",
    "LATTICE_TAILCAT_SEED",
    "LATTICE_TAILCAT_PRIVATE_KEY",
    "LATTICE_TAILCAT_PSK",
    "LATTICE_TAILCAT_KEY_FILE",
    "LATTICE_EVAL_ALLOW_SANDBOX",
    "LATTICE_SEAT_TOKEN",
];

fn is_allowed_api_key_env(name: &str) -> bool {
    let t = name.trim();
    if t.is_empty() || t.len() > 128 {
        return false;
    }
    let valid_ident = t.bytes().enumerate().all(|(i, b)| {
        if i == 0 {
            b.is_ascii_uppercase() || b == b'_'
        } else {
            b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
        }
    });
    if !valid_ident {
        return false;
    }
    !(t.starts_with("LATTICE_")
        || t.starts_with("LD_")
        || t.starts_with("DYLD_")
        || matches!(t, "PATH" | "HOME" | "SHELL" | "USER"))
}

fn is_safe_path_token(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 96
        && t != "."
        && t != ".."
        && !t.contains("..")
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_allowlisted_harness_provider(p: &str) -> bool {
    matches!(
        p,
        "codex"
            | "default"
            | "opencode"
            | "claude"
            | "agy"
            | "grok"
            | "cursor-agent"
            | "gemini"
            | "amp"
            | "aider"
            | "goose"
            | "mock"
    )
}

fn sanitize_bracketed_paste_prompt(raw: &str) -> String {
    // Prevent bracketed-paste breakout (`\x1b[201~`) or raw control-sequence injection into live TUIs.
    let stripped = raw.replace("\x1b[201~", "").replace("\x1b[200~", "");
    stripped
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || (!c.is_control() && c != '\x1b'))
        .collect()
}

/// Dynamically discovers available models and their exact supported reasoning efforts
/// for a resolved Harness Profile (Codex subscription cache, Codex native profile catalog,
/// OpenCode `opencode.json` provider models, or mock/generic defaults).
pub fn discover_catalog_for_profile(resolved: &ResolvedHarnessConfig) -> ProfileCatalog {
    let mut models: Vec<ProfileModelOption> = Vec::new();
    let mut default_model: Option<String> = resolved
        .model
        .clone()
        .filter(|m| !m.trim().is_empty() && m != "default");

    match resolved.provider.as_str() {
        "codex" | "default" => {
            let codex_home = codex_home_dir();
            if let Some(ref np) = resolved.native_profile
                && is_safe_path_token(np)
            {
                let prof_toml = codex_home.join(format!("{}.config.toml", np.trim()));
                if let Ok(raw) = fs::read_to_string(&prof_toml) {
                    if default_model.is_none() {
                        default_model = parse_simple_toml_string_key(&raw, "model");
                    }
                    if let Some(cat_path) = parse_simple_toml_string_key(&raw, "model_catalog_json") {
                        models = parse_codex_models_json(Path::new(&cat_path), false);
                    }
                }
            }
            if models.is_empty() && resolved.auth_mode == "endpoint" {
                if let Some(ref ep) = resolved.endpoint
                    && is_safe_path_token(&ep.id)
                {
                    let ep_cat = codex_home.join(format!("{}-models.json", ep.id.trim()));
                    models = parse_codex_models_json(&ep_cat, false);
                }
            }
            if models.is_empty() && resolved.auth_mode == "subscription" {
                if default_model.is_none()
                    && let Ok(raw) = fs::read_to_string(codex_home.join("config.toml"))
                {
                    default_model = parse_simple_toml_string_key(&raw, "model");
                }
                models = parse_codex_models_json(&codex_home.join("models_cache.json"), true);
            }
        }
        "opencode" => {
            let live_models = discover_opencode_cli_models();
            for slug in live_models {
                models.push(ProfileModelOption {
                    slug,
                    display_name: None,
                    efforts: vec![
                        "low".to_string(),
                        "medium".to_string(),
                        "high".to_string(),
                    ],
                    default_effort: None,
                });
            }
            if let Ok(home) = std::env::var("HOME") {
                for fname in ["opencode.jsonc", "opencode.json"] {
                    let oc_path = PathBuf::from(&home).join(".config/opencode").join(fname);
                    if let Ok(raw) = fs::read_to_string(&oc_path)
                        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                    {
                        if default_model.is_none() {
                            default_model = parsed["model"].as_str().map(String::from);
                        }
                        let target_prov = resolved
                            .endpoint
                            .as_ref()
                            .and_then(|e| e.provider_name.as_deref().or(Some(e.id.as_str())));
                        if let Some(provs) = parsed["provider"].as_object() {
                            if let Some(tp) = target_prov
                                && let Some(pobj) = provs.get(tp)
                                && let Some(mobj) = pobj["models"].as_object()
                            {
                                for (slug, info) in mobj {
                                    if models.iter().any(|m| m.slug == *slug) {
                                        continue;
                                    }
                                    let has_reasoning = info["reasoning"].as_bool().unwrap_or(false);
                                    models.push(ProfileModelOption {
                                        slug: slug.clone(),
                                        display_name: info["name"].as_str().map(String::from),
                                        efforts: if has_reasoning {
                                            vec![
                                                "low".to_string(),
                                                "medium".to_string(),
                                                "high".to_string(),
                                            ]
                                        } else {
                                            Vec::new()
                                        },
                                        default_effort: None,
                                    });
                                }
                            } else {
                                for (pname, pobj) in provs {
                                    if let Some(mobj) = pobj["models"].as_object() {
                                        for (slug, info) in mobj {
                                            let full = format!("{pname}/{slug}");
                                            if models.iter().any(|m| m.slug == full) {
                                                continue;
                                            }
                                            let has_reasoning =
                                                info["reasoning"].as_bool().unwrap_or(false);
                                            models.push(ProfileModelOption {
                                                slug: full,
                                                display_name: info["name"].as_str().map(String::from),
                                                efforts: if has_reasoning {
                                                    vec![
                                                        "low".to_string(),
                                                        "medium".to_string(),
                                                        "high".to_string(),
                                                    ]
                                                } else {
                                                    Vec::new()
                                                },
                                                default_effort: None,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            models.sort_by(|a, b| a.slug.cmp(&b.slug));
        }
        "claude" => {
            let efforts = vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
            ];
            for (slug, label) in [
                ("claude-haiku-5-5", "Claude Haiku 5.5"),
                ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
                ("claude-opus-5-5", "Claude Opus 5.5"),
                ("claude-opus-4-6", "Claude Opus 4.6"),
                ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
                ("claude-haiku-4-5", "Claude Haiku 4.5"),
            ] {
                models.push(ProfileModelOption {
                    slug: slug.to_string(),
                    display_name: Some(label.to_string()),
                    efforts: efforts.clone(),
                    default_effort: Some("high".to_string()),
                });
            }
        }
        "agy" => {
            let efforts = vec![
                "none".to_string(),
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
            ];
            for (slug, label) in [
                ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
                ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
                ("gemini-4-carbon", "Gemini 4 Carbon"),
                ("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
                ("gemini-4-helium", "Gemini 4 Helium"),
                ("gemini-3.8-flash", "Gemini 3.8 Flash"),
            ] {
                models.push(ProfileModelOption {
                    slug: slug.to_string(),
                    display_name: Some(label.to_string()),
                    efforts: efforts.clone(),
                    default_effort: Some("high".to_string()),
                });
            }
        }
        "grok" => {
            let efforts = vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
            ];
            for slug in discover_recent_grok_models() {
                if !models.iter().any(|m| m.slug == slug) {
                    models.push(ProfileModelOption {
                        slug,
                        display_name: None,
                        efforts: efforts.clone(),
                        default_effort: Some("medium".to_string()),
                    });
                }
            }
            for (slug, label) in [
                ("grok-4.6", "Grok 4.6"),
                ("grok-4.7", "Grok 4.7"),
                ("grok-4.5", "Grok 4.5"),
                ("grok-4.3", "Grok 4.3"),
                ("grok-code-fast", "Grok Code Fast"),
            ] {
                if !models.iter().any(|m| m.slug == slug) {
                    models.push(ProfileModelOption {
                        slug: slug.to_string(),
                        display_name: Some(label.to_string()),
                        efforts: efforts.clone(),
                        default_effort: Some("medium".to_string()),
                    });
                }
            }
        }
        "cursor-agent" => {
            let efforts = vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
            ];
            if let Some(ref m) = default_model {
                models.push(ProfileModelOption {
                    slug: m.clone(),
                    display_name: None,
                    efforts,
                    default_effort: Some("medium".to_string()),
                });
            }
        }
        "mock" => {}
        _ => {
            if let Some(ref m) = default_model {
                models.push(ProfileModelOption {
                    slug: m.clone(),
                    display_name: None,
                    efforts: vec![
                        "low".to_string(),
                        "medium".to_string(),
                        "high".to_string(),
                    ],
                    default_effort: None,
                });
            }
        }
    }

    // Ensure profile's explicitly pinned model is always present if set
    if let Some(ref pm) = resolved.model
        && !pm.trim().is_empty()
        && pm != "default"
        && !models.iter().any(|m| m.slug == *pm)
    {
        models.insert(
            0,
            ProfileModelOption {
                slug: pm.clone(),
                display_name: None,
                efforts: vec![
                    "low".to_string(),
                    "medium".to_string(),
                    "high".to_string(),
                ],
                default_effort: None,
            },
        );
    }

    // Compute default efforts from the default model (or union of available model efforts)
    let default_efforts = default_model
        .as_deref()
        .and_then(|dm| {
            let short = dm.rsplit('/').next().unwrap_or(dm);
            models
                .iter()
                .find(|m| m.slug == dm || m.slug == short)
                .map(|m| m.efforts.clone())
        })
        .unwrap_or_else(|| {
            if let Some(first) = models.first() {
                first.efforts.clone()
            } else if resolved.provider == "mock" {
                Vec::new()
            } else {
                vec![
                    "low".to_string(),
                    "medium".to_string(),
                    "high".to_string(),
                ]
            }
        });

    ProfileCatalog {
        profile: resolved.profile_name.clone(),
        provider: resolved.provider.clone(),
        auth_mode: resolved.auth_mode.clone(),
        default_model,
        default_efforts,
        models,
    }
}

static OPENCODE_MODELS_CACHE: std::sync::OnceLock<Mutex<(Instant, Vec<String>)>> =
    std::sync::OnceLock::new();

/// Queries `opencode models` with a 60s in-memory cache so the Evaluator and UI always show
/// the live models authenticated on the user's OpenCode server without lagging UI polls.
pub fn discover_opencode_cli_models() -> Vec<String> {
    let cache = OPENCODE_MODELS_CACHE
        .get_or_init(|| Mutex::new((Instant::now() - Duration::from_secs(3600), Vec::new())));
    if let Ok(g) = cache.lock()
        && g.0.elapsed() < Duration::from_secs(60)
        && !g.1.is_empty()
    {
        return g.1.clone();
    }
    let Some(bin) = find_harness_binary("opencode") else {
        return Vec::new();
    };
    let out = std::process::Command::new(bin)
        .arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let mut list = Vec::new();
    if let Ok(o) = out
        && o.status.success()
    {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("http")
                || trimmed.contains(' ')
                || !trimmed.contains('/')
            {
                continue;
            }
            if !list.iter().any(|s| s == trimmed) {
                list.push(trimmed.to_string());
            }
        }
    }
    if let Ok(mut g) = cache.lock() {
        *g = (Instant::now(), list.clone());
    }
    list
}

fn discover_recent_grok_models() -> Vec<String> {
    let mut found = Vec::new();
    let Ok(home) = std::env::var("HOME") else {
        return found;
    };
    let root = PathBuf::from(home).join(".grok/agent-host/sessions");
    let Ok(entries) = fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten().take(40) {
        let up = entry.path().join("usage.json");
        if let Ok(raw) = fs::read_to_string(up)
            && let Ok(doc) = serde_json::from_str::<Value>(&raw)
            && let Some(m) = doc["session"]["primaryModelId"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            && !found.iter().any(|x| x == m)
        {
            found.push(m.to_string());
        }
    }
    found
}

#[cfg(target_os = "macos")]
fn has_macos_keychain_generic_password(service: &str) -> bool {
    let Ok(mut child) = std::process::Command::new("security")
        .args(["find-generic-password", "-s", service])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return false,
        }
    }
}

/// Checks whether a coding harness is authenticated locally (never reads or prints secret values).
pub fn check_harness_auth(provider: &str) -> (bool, String) {
    let home = std::env::var("HOME").map(PathBuf::from).ok();
    let file_non_empty = |rel: &str, min_bytes: u64| -> bool {
        home.as_ref()
            .and_then(|h| fs::metadata(h.join(rel)).ok())
            .is_some_and(|m| m.is_file() && m.len() >= min_bytes)
    };
    match provider {
        "mock" => (true, "builtin-deterministic".to_string()),
        "codex" => {
            if std::env::var("OPENAI_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                (true, "OPENAI_API_KEY".to_string())
            } else if file_non_empty(".codex/auth.json", 16) {
                (true, "~/.codex/auth.json".to_string())
            } else {
                (false, "unauthenticated".to_string())
            }
        }
        "opencode" => {
            if file_non_empty(".local/share/opencode/auth.json", 16) {
                (true, "~/.local/share/opencode/auth.json".to_string())
            } else if !discover_opencode_cli_models().is_empty() {
                (true, "opencode-live-models".to_string())
            } else {
                (false, "unauthenticated".to_string())
            }
        }
        "claude" => {
            if std::env::var("ANTHROPIC_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                (true, "ANTHROPIC_API_KEY".to_string())
            } else if file_non_empty(".claude/.credentials.json", 16) {
                (true, "~/.claude/.credentials.json".to_string())
            } else if let Some(ref h) = home
                && let Ok(raw) = fs::read_to_string(h.join(".claude.json"))
                && (raw.contains("oauthAccount") || raw.contains("primaryApiKey"))
            {
                (true, "~/.claude.json".to_string())
            } else {
                #[cfg(target_os = "macos")]
                {
                    if has_macos_keychain_generic_password("Claude Code-credentials") {
                        return (true, "macos-keychain".to_string());
                    }
                }
                (false, "unauthenticated".to_string())
            }
        }
        "grok" => {
            if std::env::var("XAI_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                (true, "XAI_API_KEY".to_string())
            } else if home
                .as_ref()
                .is_some_and(|h| h.join(".grok/agent-host").is_dir())
            {
                (true, "~/.grok/agent-host".to_string())
            } else {
                (false, "unauthenticated".to_string())
            }
        }
        "agy" => {
            if home
                .as_ref()
                .is_some_and(|h| h.join(".gemini/antigravity-cli").is_dir())
            {
                (true, "~/.gemini/antigravity-cli".to_string())
            } else {
                (false, "unauthenticated".to_string())
            }
        }
        "cursor-agent" => {
            if std::env::var("CURSOR_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
                (true, "CURSOR_API_KEY".to_string())
            } else if file_non_empty(".cursor/auth.json", 16) {
                (true, "~/.cursor/auth.json".to_string())
            } else {
                (false, "unauthenticated".to_string())
            }
        }
        _ => (false, "unknown".to_string()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeModelOption {
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub recommended_for_judge: bool,
    pub is_free: bool,
    /// `"fast_decision"` | `"frontier_judge"` | `"standard"`
    pub decision_tier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeHarnessCatalog {
    pub harness: String,
    pub provider: String,
    pub installed: bool,
    pub authenticated: bool,
    pub auth_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub models: Vec<JudgeModelOption>,
}

fn classify_judge_model(slug: &str) -> (bool, bool, String) {
    let l = slug.to_ascii_lowercase();
    let is_free = l.contains("free")
        || l.contains("muse-ember")
        || l.contains("big-pickle")
        || l.contains("subq-savant")
        || l.contains("mock");
    let is_fast_decision = l.contains("haiku")
        || l.contains("flash")
        || l.contains("sol")
        || l.contains("terra")
        || l.contains("luna")
        || l.contains("mini")
        || l.contains("hydrogen")
        || l.contains("helium")
        || l.contains("muse-ember")
        || l.contains("grok-4.6");
    let is_frontier = l.contains("sonnet")
        || l.contains("opus")
        || l.contains("astra")
        || l.contains("neon")
        || l.contains("carbon")
        || l.contains("grok-4.7")
        || l.contains("deepseek-v4-pro");
    if is_fast_decision {
        (true, is_free, "fast_decision".to_string())
    } else if is_frontier {
        (true, is_free, "frontier_judge".to_string())
    } else {
        (false, is_free, "standard".to_string())
    }
}

/// Discovers live provider models across all installed harnesses along with authentication status,
/// tagging fast decision models and frontier judges for the Evaluator LLM-as-Judge selector.
pub fn discover_authenticated_judge_models(
    profiles: &[ResolvedHarnessConfig],
) -> Vec<JudgeHarnessCatalog> {
    let detected = discover_installed_harnesses();
    let mut out = Vec::new();
    let mut seen_profiles = std::collections::HashSet::new();

    for prof in profiles {
        if !seen_profiles.insert(prof.profile_name.clone()) {
            continue;
        }
        let installed = detected
            .iter()
            .any(|d| d.provider == prof.provider && d.installed)
            || find_harness_binary(&prof.provider).is_some();
        let (authenticated, auth_source) = if prof.auth_mode == "endpoint" && prof.endpoint.is_some()
        {
            (true, format!("endpoint:{}", prof.endpoint.as_ref().unwrap().id))
        } else if !installed {
            (false, "not_installed".to_string())
        } else {
            check_harness_auth(&prof.provider)
        };
        let cat = discover_catalog_for_profile(prof);
        let mut models: Vec<JudgeModelOption> = cat
            .models
            .into_iter()
            .map(|m| {
                let (rec, is_free, tier) = classify_judge_model(&m.slug);
                JudgeModelOption {
                    slug: m.slug,
                    display_name: m.display_name,
                    recommended_for_judge: rec,
                    is_free,
                    decision_tier: tier,
                }
            })
            .collect();
        if prof.provider == "mock" && models.is_empty() {
            models.push(JudgeModelOption {
                slug: "mock-decision-v1".to_string(),
                display_name: Some("Deterministic Local Judge (Mock)".to_string()),
                recommended_for_judge: true,
                is_free: true,
                decision_tier: "fast_decision".to_string(),
            });
        }
        out.push(JudgeHarnessCatalog {
            harness: prof.profile_name.clone(),
            provider: prof.provider.clone(),
            installed,
            authenticated,
            auth_source,
            default_model: cat.default_model,
            models,
        });
    }
    out
}

const MAX_JUDGE_OUTPUT_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB stdout/stderr cap per judge call

/// Isolated empty temporary working directory with RAII cleanup so untrusted judge
/// prompts can NEVER read or mutate the live repository workspace.
struct IsolatedJudgeTempDir {
    path: PathBuf,
}

impl IsolatedJudgeTempDir {
    fn create() -> Result<Self, String> {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = base.join(format!("lattice-judge-{pid}-{nanos}-{seq}"));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create isolated judge temp directory '{}': {e}",
                        candidate.display()
                    ));
                }
            }
        }
        Err("failed to allocate unique isolated judge temp directory after retries".into())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedJudgeTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JudgeHeadlessSpec {
    args: Vec<String>,
    pass_prompt_via_stdin: bool,
}

/// Builds hardened headless judge CLI arguments:
/// - Passes prompts over `stdin` (or strictly after `--`) — never vulnerable to `-p -flag` injection.
/// - Disables tools / forces read-only sandbox where supported (`--tools ""` / `--allowedTools ""`
///   for Claude, `--sandbox read-only` for Codex).
fn build_judge_headless_spec(harness: &str, model: &str, prompt: &str) -> JudgeHeadlessSpec {
    let h = harness.trim().to_ascii_lowercase();
    let m = model.trim();
    let use_model = !m.is_empty()
        && !m.eq_ignore_ascii_case("auto")
        && !m.eq_ignore_ascii_case("default")
        && is_safe_cli_value(m);

    let mut args = Vec::new();
    let pass_prompt_via_stdin = match h.as_str() {
        "opencode" => {
            args.push("run".to_string());
            if use_model {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push("--".to_string());
            args.push(prompt.to_string());
            false
        }
        "codex" => {
            args.push("exec".to_string());
            args.push("--skip-git-repo-check".to_string());
            args.push("--sandbox".to_string());
            args.push("read-only".to_string());
            if use_model {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push("-".to_string());
            true
        }
        "claude" => {
            args.push("-p".to_string());
            args.push("--output-format".to_string());
            args.push("text".to_string());
            args.push("--tools".to_string());
            args.push(String::new());
            args.push("--allowedTools".to_string());
            args.push(String::new());
            if use_model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            true
        }
        "grok" | "agy" | "cursor-agent" => {
            args.push("-p".to_string());
            if use_model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            true
        }
        _ => {
            args.push("--".to_string());
            args.push(prompt.to_string());
            false
        }
    };

    JudgeHeadlessSpec {
        args,
        pass_prompt_via_stdin,
    }
}

async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    max_bytes: u64,
) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut r) = pipe {
        let mut limited = tokio::io::AsyncReadExt::take(&mut r, max_bytes);
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut buf).await;
    }
    buf
}

/// Runs a fast, single-turn headless LLM-as-Judge decision call on an authenticated harness.
/// Executes inside an isolated empty temporary directory (never the live repo `cwd`), passes
/// untrusted prompts over `stdin` (or after `--`), disables tools / enforces read-only sandboxing
/// where supported, and caps stdout/stderr to 2 MiB.
/// Returns `(raw_stdout, latency_ms)`.
pub async fn invoke_judge_headless(
    harness: &str,
    model: &str,
    prompt: &str,
    _cwd: &Path,
) -> Result<(String, i64), String> {
    let t0 = Instant::now();
    let h = harness.trim().to_ascii_lowercase();
    let m = model.trim();

    if h == "mock" {
        // Deterministic local decision judge for unit tests & offline checks
        let lower = prompt.to_ascii_lowercase();
        let pass = !lower.contains("mock_force_fail");
        let score = if pass { 0.95 } else { 0.15 };
        let resp = serde_json::json!({
            "decision": if pass { "pass" } else { "fail" },
            "score": score,
            "rationale": if pass {
                "Deterministic mock judge verified output satisfies rubric."
            } else {
                "Deterministic mock judge flagged failure marker."
            },
            "criteria": { "accuracy": score, "completeness": score }
        })
        .to_string();
        return Ok((resp, t0.elapsed().as_millis().max(1) as i64));
    }

    if !is_allowlisted_harness_provider(&h) {
        return Err(format!("unsupported judge harness provider '{h}'"));
    }
    let bin = find_harness_binary(&h)
        .ok_or_else(|| format!("judge harness '{h}' binary is not installed"))?;

    let isolated_dir = IsolatedJudgeTempDir::create()?;
    let spec = build_judge_headless_spec(&h, m, prompt);

    let mut cmd = tokio::process::Command::new(&bin);
    cmd.current_dir(isolated_dir.path())
        .env("LATTICE_TRACE_SKIP", "1")
        .env("LATTICE_TRACE_ORIGIN", "eval_judge")
        .env_remove("LATTICE_SEAT_ID")
        .env_remove("LATTICE_CONTROL_TOKEN")
        .env_remove("LATTICE_SEAT_TOKEN")
        .stdin(if spec.pass_prompt_via_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for secret_env in SENSITIVE_DAEMON_ENV_VARS {
        cmd.env_remove(secret_env);
    }
    cmd.args(&spec.args);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn judge '{h}': {e}"))?;

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let prompt_bytes = if spec.pass_prompt_via_stdin {
        prompt.as_bytes().to_vec()
    } else {
        Vec::new()
    };

    let io_res = tokio::time::timeout(Duration::from_secs(90), async {
        let write_in = async move {
            if let Some(mut w) = stdin_pipe {
                let _ = tokio::io::AsyncWriteExt::write_all(&mut w, &prompt_bytes).await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut w).await;
            }
        };
        let read_out = read_pipe_capped(stdout_pipe, MAX_JUDGE_OUTPUT_BYTES);
        let read_err = read_pipe_capped(stderr_pipe, MAX_JUDGE_OUTPUT_BYTES);
        let (_, so, se, st) = tokio::join!(write_in, read_out, read_err, child.wait());
        st.map(|status| (status, so, se))
    })
    .await;

    let (status, stdout_bytes, stderr_bytes) = match io_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(e)) => return Err(format!("failed waiting on judge '{h}': {e}")),
        Err(_) => {
            let _ = child.kill().await;
            return Err(format!("judge invocation timed out after 90s ({h}/{m})"));
        }
    };
    drop(isolated_dir);

    let latency_ms = t0.elapsed().as_millis().max(1) as i64;
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    if !status.success() {
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit code {:?}", status.code())
        };
        return Err(format!("judge {h}/{m} failed: {msg}"));
    }
    if stdout.is_empty() {
        return Err(format!("judge {h}/{m} returned empty response"));
    }
    Ok((stdout, latency_ms))
}

fn toml_quote(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| format!("\"{s}\""))
        .replace('\x7f', "\\u007f")
}

fn is_safe_cli_value(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 256
        && !t.starts_with('-')
        && !t.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn effective_model<'a>(
    model_override: Option<&'a str>,
    resolved: &'a ResolvedHarnessConfig,
) -> Option<String> {
    let is_auto = |m: &str| {
        let t = m.trim();
        t.is_empty() || t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto")
    };
    let raw = model_override
        .filter(|m| !is_auto(m))
        .or_else(|| resolved.model.as_deref().filter(|m| !is_auto(m)))?
        .trim();
    if !is_safe_cli_value(raw) {
        return None;
    }
    if resolved.provider == "opencode"
        && !raw.contains('/')
        && let Some(ref ep) = resolved.endpoint
        && let Some(ref prov) = ep.provider_name
        && is_safe_cli_value(prov)
    {
        return Some(format!("{}/{raw}", prov.trim()));
    }
    Some(raw.to_string())
}

fn collect_codex_profile_args_and_env(
    resolved: &ResolvedHarnessConfig,
    args: &mut Vec<String>,
    env_set: &mut HashMap<String, String>,
    env_remove: &mut Vec<String>,
) {
    if let Some(ref np) = resolved.native_profile
        && is_safe_cli_value(np)
    {
        args.push("-p".to_string());
        args.push(np.trim().to_string());
    }
    if resolved.auth_mode == "subscription" {
        env_remove.push("OPENAI_BASE_URL".to_string());
        env_remove.push("OPENAI_API_BASE".to_string());
    } else if let Some(ref ep) = resolved.endpoint
        && !ep.base_url.trim().is_empty()
        && ep
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !ep.id.is_empty()
    {
        let pid = &ep.id;
        let wire = if ep.wire_api == "chat" {
            "chat"
        } else {
            "responses"
        };
        args.push("-c".to_string());
        args.push(format!("model_provider={}", toml_quote(pid)));
        args.push("-c".to_string());
        args.push(format!(
            "model_providers.{pid}.name={}",
            toml_quote(&ep.label)
        ));
        args.push("-c".to_string());
        args.push(format!(
            "model_providers.{pid}.base_url={}",
            toml_quote(&ep.base_url)
        ));
        args.push("-c".to_string());
        args.push(format!(
            "model_providers.{pid}.wire_api={}",
            toml_quote(wire)
        ));
        if let Some(ref key_env) = ep.api_key_env
            && is_allowed_api_key_env(key_env)
        {
            args.push("-c".to_string());
            args.push(format!(
                "model_providers.{pid}.env_key={}",
                toml_quote(key_env.trim())
            ));
        }
        env_set.insert("OPENAI_BASE_URL".to_string(), ep.base_url.clone());
    }
    args.extend(resolved.extra_args.iter().cloned());
}

fn collect_endpoint_env_for_provider(
    resolved: &ResolvedHarnessConfig,
    env_set: &mut HashMap<String, String>,
    env_remove: &mut Vec<String>,
) {
    if resolved.auth_mode == "subscription" {
        match resolved.provider.as_str() {
            "claude" => {
                env_remove.push("ANTHROPIC_BASE_URL".to_string());
                env_remove.push("ANTHROPIC_AUTH_TOKEN".to_string());
            }
            "opencode" | "agy" => {}
            _ => {
                env_remove.push("OPENAI_BASE_URL".to_string());
            }
        }
        return;
    }
    if let Some(ref ep) = resolved.endpoint
        && !ep.base_url.trim().is_empty()
    {
        match resolved.provider.as_str() {
            "claude" => {
                env_set.insert("ANTHROPIC_BASE_URL".to_string(), ep.base_url.clone());
                if let Some(ref key_env) = ep.api_key_env
                    && is_allowed_api_key_env(key_env)
                    && let Ok(val) = std::env::var(key_env.trim())
                {
                    env_set.insert("ANTHROPIC_AUTH_TOKEN".to_string(), val);
                }
            }
            _ => {
                env_set.insert("OPENAI_BASE_URL".to_string(), ep.base_url.clone());
            }
        }
    }
}

/// Builds the exact program, CLI arguments, and env overrides for launching an interactive
/// coding harness TUI inside a daemon-owned POSIX PTY (Orchestrator or Seat takeover).
/// Reads the user's configured default `"model"` from `~/.config/opencode/opencode.json`
/// (or `opencode.jsonc`) so interactive OpenCode TUIs and headless runs ALWAYS pass `--model`
/// explicitly instead of letting OpenCode's TUI state cache pick an unrelated or quota-capped model.
fn configured_opencode_default_model() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    for fname in ["opencode.json", "opencode.jsonc"] {
        let p = PathBuf::from(&home).join(".config/opencode").join(fname);
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(m) = parsed["model"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && is_safe_cli_value(s))
        {
            return Some(m.to_string());
        }
    }
    None
}

pub fn build_interactive_pty_command(
    resolved: &ResolvedHarnessConfig,
    cwd: &Path,
    initial_prompt: Option<&str>,
    resume_session_id: Option<&str>,
    is_orchestrator: bool,
    runtime_dir_hint: Option<&Path>,
) -> Result<InteractivePtyCommand, String> {
    let cwd_str = cwd.display().to_string();
    let mut args = Vec::new();
    let mut env_set = HashMap::new();
    let mut env_remove = Vec::new();
    let model = effective_model(None, resolved);
    let safe_resume_id = resume_session_id
        .map(str::trim)
        .filter(|s| is_safe_cli_value(s));
    let safe_effort = resolved
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|e| *e != "default" && is_safe_cli_value(e));
    let safe_extra_args: Vec<String> = resolved
        .extra_args
        .iter()
        .filter(|a| !a.is_empty() && a.as_str() != "--" && !a.bytes().any(|b| b < 0x20 || b == 0x7f))
        .cloned()
        .collect();

    match resolved.provider.as_str() {
        "codex" | "default" => {
            // Suppress startup update prompts and pre-trust the authorized Lattice repo/worktree
            // via inline TOML table (handles dots/spaces in paths like `.local/share/lattice/worktrees`
            // without triggering `config/batchWrite` on user `~/.codex/*.toml`).
            let trust_override = format!(
                "projects={{{}={{trust_level=\"trusted\"}}}}",
                toml_quote(&cwd_str)
            );
            args.push("-c".to_string());
            args.push("check_for_update_on_startup=false".to_string());
            args.push("-c".to_string());
            args.push(trust_override);
            if let Some(tid) = safe_resume_id
                && !is_orchestrator
            {
                collect_codex_profile_args_and_env(resolved, &mut args, &mut env_set, &mut env_remove);
                if let Some(m) = model {
                    args.push("-m".to_string());
                    args.push(m);
                }
                if let Some(effort) = safe_effort {
                    args.push("-c".to_string());
                    args.push(format!(
                        "model_reasoning_effort={}",
                        toml_quote(effort)
                    ));
                }
                args.push("resume".to_string());
                args.push("--".to_string());
                args.push(tid.to_string());
            } else {
                if is_orchestrator {
                    args.extend([
                        "-s".to_string(),
                        "danger-full-access".to_string(),
                        "-a".to_string(),
                        "never".to_string(),
                    ]);
                }
                args.push("-C".to_string());
                args.push(cwd_str);
                collect_codex_profile_args_and_env(resolved, &mut args, &mut env_set, &mut env_remove);
                if let Some(m) = model {
                    args.push("-m".to_string());
                    args.push(m);
                }
                if let Some(effort) = safe_effort {
                    args.push("-c".to_string());
                    args.push(format!(
                        "model_reasoning_effort={}",
                        toml_quote(effort)
                    ));
                }
                if let Some(prompt) = initial_prompt {
                    args.push("--".to_string());
                    args.push(prompt.to_string());
                }
            }
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str("codex"),
                args,
                env_set,
                env_remove,
            })
        }
        "opencode" => {
            collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
            let has_server_mode = safe_extra_args.iter().any(|a| {
                a == "--standalone" || a == "--server" || a.starts_with("--server=")
            });
            if !has_server_mode {
                args.push("--standalone".to_string());
            }
            if is_orchestrator {
                args.push("--auto".to_string());
            }
            if let Some(sid) = safe_resume_id
                && !is_orchestrator
            {
                args.push("--session".to_string());
                args.push(sid.to_string());
            }
            // Note: OpenCode v2.6+ root interactive TUI (`opencode [flags]`) does NOT accept
            // `--model` (only `opencode run` does). Pass the resolved/configured model via
            // `OPENCODE_CONFIG_CONTENT` so the TUI honors it without failing flag parsing!
            if let Some(m) = model.or_else(configured_opencode_default_model) {
                env_set.insert(
                    "OPENCODE_CONFIG_CONTENT".to_string(),
                    json!({ "model": m }).to_string(),
                );
            }
            if let Some(prompt) = initial_prompt {
                args.push("--prompt".to_string());
                args.push(prompt.to_string());
            }
            args.extend(safe_extra_args.iter().cloned());
            args.push(cwd_str);
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str("opencode"),
                args,
                env_set,
                env_remove,
            })
        }
        "claude" => {
            collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
            if is_orchestrator {
                args.push("--dangerously-skip-permissions".to_string());
            }
            if let Some(sid) = safe_resume_id
                && !is_orchestrator
            {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            if let Some(effort) = safe_effort {
                args.push("--effort".to_string());
                args.push(effort.to_string());
            }
            args.extend(safe_extra_args.iter().cloned());
            if let Some(prompt) = initial_prompt {
                args.push("--".to_string());
                args.push(prompt.to_string());
            }
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str("claude"),
                args,
                env_set,
                env_remove,
            })
        }
        "agy" => {
            collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
            if is_orchestrator {
                args.push("--dangerously-skip-permissions".to_string());
            }
            if let Some(sid) = safe_resume_id
                && !is_orchestrator
            {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            if let Some(effort) = safe_effort {
                args.push("--effort".to_string());
                args.push(effort.to_string());
            }
            args.extend(safe_extra_args.iter().cloned());
            if let Some(prompt) = initial_prompt {
                args.push("--prompt-interactive".to_string());
                args.push(prompt.to_string());
            }
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str("agy"),
                args,
                env_set,
                env_remove,
            })
        }
        "grok" | "cursor-agent" => {
            collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
            if is_orchestrator {
                args.push("--always-approve".to_string());
            }
            args.push("--cwd".to_string());
            args.push(cwd_str);
            if let Some(sid) = safe_resume_id
                && !is_orchestrator
            {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            if let Some(effort) = safe_effort {
                args.push("--reasoning-effort".to_string());
                args.push(effort.to_string());
            }
            args.extend(safe_extra_args.iter().cloned());
            if let Some(prompt) = initial_prompt {
                args.push("--".to_string());
                args.push(prompt.to_string());
            }
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str(&resolved.provider),
                args,
                env_set,
                env_remove,
            })
        }
        "gemini" | "amp" | "aider" | "goose" => {
            collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            args.extend(safe_extra_args.iter().cloned());
            if let Some(prompt) = initial_prompt {
                if resolved.provider == "gemini" {
                    args.push("-i".to_string());
                    args.push(prompt.to_string());
                } else {
                    args.push("--".to_string());
                    args.push(prompt.to_string());
                }
            }
            Ok(InteractivePtyCommand {
                program: resolve_harness_program_str(&resolved.provider),
                args,
                env_set,
                env_remove,
            })
        }
        "mock" => {
            let rt = runtime_dir_hint
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| cwd_str.clone());
            let bash_bin = lattice_core::default_bash_path();
            let is_bash = bash_bin.ends_with("bash");
            let exec_tail = if is_bash {
                format!("exec {bash_bin} --norc")
            } else {
                format!("exec {bash_bin}")
            };
            // Pass profile_name and runtime_dir as positional argv ("$1", "$2") — NEVER interpolate into bash -c!
            let banner_script = format!(
                "printf '\\033[1;36mLattice PTY (%s)\\033[0m\\nLATTICE_ENV=1 | runtime=%s\\nRun `lattice bundle list` or switch harness profile in Settings.\\n\\n' \"$1\" \"$2\"; {exec_tail}"
            );
            for s in SENSITIVE_DAEMON_ENV_VARS {
                env_remove.push((*s).to_string());
            }
            let mut mock_args = Vec::with_capacity(6);
            if is_bash {
                mock_args.push("--norc".to_string());
            }
            mock_args.extend([
                "-c".to_string(),
                banner_script,
                "--".to_string(),
                resolved.profile_name.clone(),
                rt,
            ]);
            Ok(InteractivePtyCommand {
                program: bash_bin.to_string(),
                args: mock_args,
                env_set,
                env_remove,
            })
        }
        other => {
            if is_allowlisted_harness_provider(other) && find_harness_binary(other).is_some() {
                collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
                for s in SENSITIVE_DAEMON_ENV_VARS {
                    env_remove.push((*s).to_string());
                }
                if let Some(m) = model {
                    args.push("--model".to_string());
                    args.push(m);
                }
                args.extend(resolved.extra_args.iter().cloned());
                if let Some(prompt) = initial_prompt {
                    args.push("--".to_string());
                    args.push(prompt.to_string());
                }
                Ok(InteractivePtyCommand {
                    program: resolve_harness_program_str(other),
                    args,
                    env_set,
                    env_remove,
                })
            } else {
                Err(format!(
                    "unsupported or uninstalled harness provider '{other}' (profile '{}'); run `lattice harness detect` to see installed harnesses",
                    resolved.profile_name
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentTurn {
    pub seq: i64,
    pub role: String,
    pub event_kind: String,
    pub content_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSnapshot {
    pub path: String,
    pub branch: String,
    pub head_sha: String,
    pub dirty_files: Vec<String>,
}

/// Deterministically builds a Draft 2020-12 compliant SwapHandoffPacket (`ADR-0015`, `AT-04`).
#[allow(clippy::too_many_arguments)]
pub fn build_swap_handoff_packet(
    run_id: &str,
    seat_id: &str,
    from_harness: &str,
    to_harness: &str,
    native_session_id: Option<String>,
    step_id: &str,
    role: &str,
    instructions: &str,
    completion_criteria: &str,
    all_turns: &[RecentTurn],
    max_turns: usize,
    max_chars: usize,
    pending_message_ids: Vec<String>,
    artifact_refs: Vec<Value>,
    worktree_state: Option<WorktreeSnapshot>,
) -> (FidelityTier, Value) {
    let same_harness_resume = from_harness == to_harness && native_session_id.is_some();

    let mut kept_rev = Vec::new();
    let mut used_chars = 0usize;
    for turn in all_turns.iter().rev() {
        if kept_rev.len() >= max_turns {
            break;
        }
        let len = turn.content_text.len();
        if !kept_rev.is_empty() && used_chars + len > max_chars {
            break;
        }
        used_chars += len;
        kept_rev.push(turn.clone());
    }
    kept_rev.reverse();
    let omitted = all_turns.len().saturating_sub(kept_rev.len());

    let fidelity = if same_harness_resume {
        FidelityTier::NativeResume
    } else if omitted == 0 {
        FidelityTier::ReconstructedHistory
    } else {
        FidelityTier::SummaryOnly
    };

    let fidelity_str = match fidelity {
        FidelityTier::NativeResume => "native_resume",
        FidelityTier::ReconstructedHistory => "reconstructed_history",
        FidelityTier::SummaryOnly => "summary_only",
    };

    let packet = json!({
        "record_kind": "swap_handoff_packet",
        "handoff_version": "1",
        "run_id": run_id,
        "seat_id": seat_id,
        "from_harness": from_harness,
        "to_harness": to_harness,
        "fidelity_tier": fidelity_str,
        "native_session_id": if same_harness_resume { native_session_id } else { None },
        "step_contract": {
            "step_id": step_id,
            "role": role,
            "instructions": instructions,
            "completion_criteria": completion_criteria
        },
        "recent_turns": kept_rev,
        "omitted_turn_count": omitted,
        "full_transcript_artifact_id": null,
        "pending_message_ids": pending_message_ids,
        "artifact_refs": artifact_refs,
        "worktree_state": worktree_state.map(|w| json!({
            "path": w.path,
            "branch": w.branch,
            "head_sha": w.head_sha,
            "dirty_files": w.dirty_files,
            "diff_artifact_id": null
        })),
        "created_at": now_rfc3339()
    });

    (fidelity, packet)
}

/// Inspects live Git worktree metadata if `path` is inside a Git working tree.
pub fn inspect_worktree(path: &Path) -> Option<WorktreeSnapshot> {
    const SAFE_GIT_ARGS: [&str; 8] = [
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.sshCommand=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.ext.allow=never",
    ];
    let branch_out = std::process::Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", path.to_str()?, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !branch_out.status.success() {
        return None;
    }
    let sha_out = std::process::Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", path.to_str()?, "rev-parse", "HEAD"])
        .output()
        .ok()?;
    let status_out = std::process::Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", path.to_str()?, "status", "--porcelain"])
        .output()
        .ok()?;

    let branch = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_string();
    let head_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
    let dirty_files = String::from_utf8_lossy(&status_out.stdout)
        .lines()
        .filter_map(|l| l.get(3..).map(|s| s.trim().to_string()))
        .collect();

    Some(WorktreeSnapshot {
        path: path.display().to_string(),
        branch,
        head_sha,
        dirty_files,
    })
}

/// Dispatches execution to the requested harness adapter (`codex`, `opencode`, `mock`).
pub async fn run_adapter_turn(
    inv: &AdapterInvocation,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let resolved = inv
        .resolved_harness
        .clone()
        .unwrap_or_else(|| resolve_harness_profile(&inv.harness, &[], &[]));

    let uses_live_pty = matches!(resolved.provider.as_str(), "codex" | "default" | "agy");
    if !uses_live_pty {
        pty.ensure_virtual_screen(&inv.seat_id, 100, 30);
        pty.feed_virtual(
            &inv.seat_id,
            format!(
                "\x1b[1;36m[lattice] seat={} harness={} step={} (attempt {})\x1b[0m\r\n",
                inv.seat_id, inv.harness, inv.step_id, inv.attempt_index
            )
            .as_bytes(),
        );
    }

    if let Some(act) = &inv.activity {
        act.record(
            &inv.seat_id,
            "thinking",
            "boot",
            format!("starting {} ({})", resolved.profile_name, resolved.auth_mode),
        );
    }

    let res = match resolved.provider.as_str() {
        "codex" | "default" => run_codex(inv, &resolved, pty).await,
        "opencode" => run_opencode(inv, &resolved, pty).await,
        "agy" => run_agy(inv, &resolved, pty).await,
        "mock" => run_mock(inv, pty).await,
        other
            if matches!(
                other,
                "claude" | "grok" | "cursor-agent" | "gemini" | "amp" | "aider" | "goose"
            ) =>
        {
            run_generic_cli_harness(inv, &resolved, pty).await
        }
        other => Err(AdapterError::UnsupportedHarness(other.to_string())),
    };

    if let Some(act) = &inv.activity {
        act.clear_seat(&inv.seat_id);
    }

    if !uses_live_pty {
        pty.clear_seat_attach_spec(&inv.seat_id);
        if pty.has_real_pty(&inv.seat_id) {
            // Viewer had upgraded this seat to a live interactive harness PTY (e.g. `opencode --session`);
            // preserve its final rendered screen snapshot and cleanly terminate the viewer process!
            pty.stop_viewer_pty(&inv.seat_id, if res.is_ok() { 0 } else { 1 });
        } else {
            match &res {
                Ok(r) => {
                    pty.feed_virtual(
                        &inv.seat_id,
                        format!("\r\n\x1b[32m[lattice] turn finished: {:?}\x1b[0m\r\n", r.outcome)
                            .as_bytes(),
                    );
                    pty.mark_virtual_exited(&inv.seat_id, 0);
                }
                Err(e) => {
                    pty.feed_virtual(
                        &inv.seat_id,
                        format!("\r\n\x1b[31m[lattice] adapter error: {e}\x1b[0m\r\n").as_bytes(),
                    );
                    pty.mark_virtual_exited(&inv.seat_id, 1);
                }
            }
        }
    }
    res
}

fn codex_sessions_root() -> PathBuf {
    if let Ok(ch) = std::env::var("CODEX_HOME")
        && !ch.trim().is_empty()
    {
        return PathBuf::from(ch).join("sessions");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".codex").join("sessions");
    }
    PathBuf::from(".codex/sessions")
}

/// Scans recent Codex session rollout JSONL files to find the exact rollout belonging to this turn.
fn find_codex_rollout_file(
    sessions_root: &Path,
    marker: &str,
    resume_session_id: Option<&str>,
    min_mtime: std::time::SystemTime,
) -> Option<PathBuf> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let Ok(years) = fs::read_dir(sessions_root) else {
        return None;
    };
    for y in years.flatten() {
        let Ok(months) = fs::read_dir(y.path()) else {
            continue;
        };
        for m in months.flatten() {
            let Ok(days) = fs::read_dir(m.path()) else {
                continue;
            };
            for d in days.flatten() {
                let Ok(files) = fs::read_dir(d.path()) else {
                    continue;
                };
                for f in files.flatten() {
                    let p = f.path();
                    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                        continue;
                    }
                    if let Some(tid) = resume_session_id
                        && name.ends_with(&format!("-{tid}.jsonl"))
                    {
                        return Some(p);
                    }
                    if let Ok(meta) = f.metadata()
                        && let Ok(mtime) = meta.modified()
                        && mtime >= min_mtime
                    {
                        candidates.push((mtime, p));
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in candidates.into_iter().take(24) {
        if let Ok(content) = fs::read_to_string(&path)
            && content.contains(marker)
        {
            return Some(path);
        }
    }
    None
}

/// Built-in Codex adapter running inside a REAL live interactive Codex TUI POSIX PTY (`pty.spawn`)
/// so clicking any running or completed node in the Graph view opens the exact live Codex TUI!
/// Deterministically tracks tool icons, tokens, session ID, and `task_complete` via Codex's rollout JSONL.
async fn run_codex(
    inv: &AdapterInvocation,
    resolved: &ResolvedHarnessConfig,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let t0 = Instant::now();
    let started_sys = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(5))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

    let marker = format!("lattice-turn:{}:{}", inv.seat_id, inv.instance_id);
    let tagged_prompt = format!("[{marker}]\n{}", inv.prompt);

    let sandbox_flag = if inv.is_orchestrator {
        "danger-full-access"
    } else if matches!(inv.workspace_mode.as_str(), "read_only" | "shared_read_only") {
        "read-only"
    } else {
        "workspace-write"
    };

    let reuse_live_pty = pty.has_real_pty(&inv.seat_id) && inv.resume_session_id.is_some();

    if reuse_live_pty {
        // Seat already has a live interactive Codex TUI running — send sanitized bracketed paste!
        let safe_prompt = sanitize_bracketed_paste_prompt(&tagged_prompt);
        let paste = format!("\x1b[200~{safe_prompt}\x1b[201~\r");
        let _ = pty.write_input(&inv.seat_id, paste.as_bytes());
    } else {
        let mut profile_args = Vec::new();
        let mut env_set = HashMap::new();
        let mut env_remove = Vec::new();
        collect_codex_profile_args_and_env(
            resolved,
            &mut profile_args,
            &mut env_set,
            &mut env_remove,
        );
        for s in SENSITIVE_DAEMON_ENV_VARS {
            env_remove.push((*s).to_string());
        }
        env_set.insert(
            "SHELL".to_string(),
            lattice_core::default_bash_path().to_string(),
        );
        for (k, v) in &inv.extra_env {
            env_set.insert(k.clone(), v.clone());
        }
        if !inv.is_orchestrator {
            env_remove.push("LATTICE_CONTROL_TOKEN".to_string());
        }

        let cwd_str = inv.cwd.display().to_string();
        let trust_override = format!(
            "projects={{{}={{trust_level=\"trusted\"}}}}",
            toml_quote(&cwd_str)
        );
        let mut args = vec![
            "-s".to_string(),
            sandbox_flag.to_string(),
            "-a".to_string(),
            "never".to_string(),
            "-c".to_string(),
            "check_for_update_on_startup=false".to_string(),
            "-c".to_string(),
            trust_override,
        ];
        args.extend(profile_args);
        if let Some(m) = effective_model(inv.model.as_deref(), resolved) {
            args.push("-m".to_string());
            args.push(m);
        }
        if let Some(ref effort) = inv.reasoning_effort
            && !effort.trim().is_empty()
            && effort.trim() != "default"
        {
            args.push("-c".to_string());
            args.push(format!(
                "model_reasoning_effort={}",
                toml_quote(effort.trim())
            ));
        }

        let send_prompt_after_boot = if let Some(tid) = inv
            .resume_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| is_safe_cli_value(s))
        {
            args.push("resume".to_string());
            args.push("--".to_string());
            args.push(tid.to_string());
            true
        } else {
            args.push("-C".to_string());
            args.push(cwd_str);
            args.push("--".to_string());
            args.push(tagged_prompt.clone());
            false
        };

        let pty_clone = pty.clone();
        let spec = PtySpawnSpec {
            seat_id: inv.seat_id.clone(),
            program: resolve_harness_program_str("codex"),
            args,
            cwd: inv.cwd.clone(),
            cols: 110,
            rows: 32,
            env: env_set,
            env_remove,
            sandbox: if inv.is_orchestrator {
                None
            } else {
                inv.sandbox.clone()
            },
        };
        tokio::task::spawn_blocking(move || pty_clone.spawn(spec))
            .await
            .map_err(|e| AdapterError::ExecutionFailed {
                code: None,
                message: format!("failed to join codex PTY spawn task: {e}"),
            })?
            .map_err(|e| AdapterError::ExecutionFailed {
                code: None,
                message: format!("failed to spawn live codex PTY: {e}"),
            })?;

        if send_prompt_after_boot {
            tokio::time::sleep(Duration::from_millis(1600)).await;
            let safe_prompt = sanitize_bracketed_paste_prompt(&tagged_prompt);
            let paste = format!("\x1b[200~{safe_prompt}\x1b[201~\r");
            let _ = pty.write_input(&inv.seat_id, paste.as_bytes());
        }
    }

    if let Some(act) = &inv.activity {
        act.record(&inv.seat_id, "thinking", "reasoning", "codex live TUI active");
    }

    let sessions_root = codex_sessions_root();
    let mut rollout_path: Option<PathBuf> = None;
    let mut processed_lines: usize = 0;
    let mut seen_marker = false;
    let mut thread_id = inv.resume_session_id.clone();
    let mut assistant_text = String::new();
    let mut cum_in: Option<u64> = None;
    let mut cum_out: Option<u64> = None;
    let mut cum_cached_in: Option<u64> = None;
    let mut tool_calls: u64 = 0;
    let mut tool_breakdown: HashMap<String, u64> = HashMap::new();
    let mut completed = false;
    let mut pty_dead_since: Option<Instant> = None;

    loop {
        if rollout_path.is_none() {
            rollout_path = find_codex_rollout_file(
                &sessions_root,
                &marker,
                inv.resume_session_id.as_deref(),
                started_sys,
            );
        }

        if let Some(ref path) = rollout_path
            && let Ok(content) = fs::read_to_string(path)
        {
            let lines: Vec<&str> = content.lines().collect();
            for line in lines.iter().skip(processed_lines) {
                processed_lines += 1;
                if line.contains(&marker) {
                    seen_marker = true;
                }
                let Ok(ev) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let payload = &ev["payload"];
                match ev_type {
                    "session_meta" => {
                        if let Some(sid) = payload["id"].as_str() {
                            thread_id = Some(sid.to_string());
                        }
                    }
                    "response_item" if seen_marker => {
                        let pt = payload["type"].as_str().unwrap_or("");
                        if pt == "function_call" || pt == "custom_tool_call" {
                            let tool_name = payload["name"].as_str().unwrap_or("tool");
                            let kind = match tool_name {
                                "exec" | "shell" | "shell_command" | "bash" => "bash",
                                "apply_patch" | "edit_file" | "write_file" => "edit",
                                "read_file" | "view_file" => "read",
                                "grep" | "search" | "glob" | "web_search" => "search",
                                _ => "mcp",
                            };
                            tool_calls += 1;
                            *tool_breakdown.entry(kind.to_string()).or_insert(0) += 1;
                            if let Some(act) = &inv.activity {
                                act.record(&inv.seat_id, "tool", kind, tool_name.to_string());
                            }
                        } else if pt == "reasoning"
                            && let Some(act) = &inv.activity
                        {
                            act.record(&inv.seat_id, "thinking", "reasoning", "reasoning...");
                        }
                    }
                    "event_msg" if seen_marker => {
                        let pt = payload["type"].as_str().unwrap_or("");
                        match pt {
                            "token_count" => {
                                if let Some(u) = payload["info"]["total_token_usage"].as_object() {
                                    cum_in = u.get("input_tokens").and_then(|v| v.as_u64());
                                    cum_out = u.get("output_tokens").and_then(|v| v.as_u64());
                                    cum_cached_in =
                                        u.get("cached_input_tokens").and_then(|v| v.as_u64());
                                }
                            }
                            "task_complete" => {
                                if let Some(msg) = payload["last_agent_message"].as_str() {
                                    assistant_text = msg.to_string();
                                }
                                completed = true;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }

        if completed {
            break;
        }

        if !pty.has_real_pty(&inv.seat_id) {
            let since = *pty_dead_since.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_millis(800) {
                return Err(AdapterError::ExecutionFailed {
                    code: None,
                    message: "live codex PTY exited before task_complete".to_string(),
                });
            }
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let latency_ms = t0.elapsed().as_millis() as u64;
    let (delta_in, delta_out) = match (cum_in, cum_out, inv.previous_cumulative_tokens) {
        (Some(ci), Some(co), Some((pi, po))) => {
            (Some(ci.saturating_sub(pi)), Some(co.saturating_sub(po)))
        }
        (ci, co, _) => (ci, co),
    };

    let outcome = classify_structured_directives(&assistant_text);
    Ok(AdapterTurnResult {
        outcome,
        assistant_text,
        native_session_id: thread_id,
        metrics: TurnMetrics {
            latency_ms,
            input_tokens: delta_in,
            output_tokens: delta_out,
            cached_input_tokens: cum_cached_in,
            tool_calls,
            tool_breakdown,
            cost_usd: None, // Codex does not report cost_usd (CONV-02)
        },
        cumulative_tokens: cum_in.zip(cum_out),
        warnings: Vec::new(),
        emitted_outputs: serde_json::Map::new(),
    })
}

/// Enriches a seat's `SandboxPolicy` with read-only access to the harness executable's directory
/// (including symlink target) and read-write access to known harness auth/state/cache directories,
/// while strictly preserving all `hard_denied_paths()` (Lattice secrets, SSH, AWS, etc.).
fn enrich_sandbox_policy_for_harness(
    base: &lattice_sandbox::SandboxPolicy,
    program: &Path,
) -> lattice_sandbox::SandboxPolicy {
    let mut pol = base.clone();
    let denied = pol.hard_denied_paths();
    let is_denied = |p: &Path| {
        denied
            .iter()
            .any(|d| p == d || p.starts_with(d) || d.starts_with(p))
    };
    let push_ro = |pol: &mut lattice_sandbox::SandboxPolicy, p: PathBuf| {
        if p.exists() && !is_denied(&p) && !pol.extra_ro_paths.contains(&p) {
            pol.extra_ro_paths.push(p);
        }
    };
    let push_rw = |pol: &mut lattice_sandbox::SandboxPolicy, p: PathBuf| {
        if p.exists() && !is_denied(&p) && !pol.extra_rw_paths.contains(&p) {
            pol.extra_rw_paths.push(p);
        }
    };

    if let Some(parent) = program.parent() {
        push_ro(&mut pol, parent.to_path_buf());
    }
    if let Ok(canon) = program.canonicalize()
        && let Some(parent) = canon.parent()
    {
        push_ro(&mut pol, parent.to_path_buf());
    }
    if let Some(home) = lattice_core::platform::home_dir() {
        for rel in [".local/bin", ".opencode/bin", ".cargo/bin", ".nvm"] {
            push_ro(&mut pol, home.join(rel));
        }
        for rel in [
            ".config/opencode",
            ".local/share/opencode",
            ".local/state/opencode",
            ".cache/opencode",
            ".opencode",
            ".codex",
            ".claude",
            ".cursor",
            ".gemini",
            ".grok",
        ] {
            push_rw(&mut pol, home.join(rel));
        }
    }
    pol
}

/// Builds a `tokio::process::Command` wrapped in `lattice-sandbox` when `inv.sandbox` is active
/// (and `!inv.is_orchestrator`). On Linux, attaches a `pre_exec` hook applying Landlock LSM +
/// `seccomp-bpf` anti-escape filter when `bwrap` is unavailable (`!wrapped.enforced`).
/// Note: when `bwrap` wraps the command (`wrapped.enforced == true`), `pre_exec` MUST NOT block
/// `SYS_mount` because `bwrap` itself requires `mount("/", MS_SLAVE|MS_REC)` during namespace setup
/// before dropping all capabilities (`--cap-drop ALL`) and exec'ing the sandboxed child.
/// RAII guard that guarantees the entire process group of a spawned headless seat subprocess
/// (`bwrap` / `opencode run` / CLI harness) is cleanly terminated when the seat turn completes,
/// errors, times out, or is cancelled — zero lingering background child processes can survive.
struct ChildProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(not(unix))]
    _phantom: (),
}

impl ChildProcessGroupGuard {
    fn from_child(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        {
            let pgid = child
                .id()
                .and_then(|p| i32::try_from(p).ok())
                .filter(|&p| p > 1);
            Self { pgid }
        }
        #[cfg(not(unix))]
        {
            let _ = child;
            Self { _phantom: () }
        }
    }

    /// Reaps any lingering descendants in the child's process group after normal exit or failure.
    fn reap_process_group(&mut self, immediate_kill: bool) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            unsafe {
                // Only signal if any process in this dedicated process group is still alive.
                if libc::kill(-pgid, 0) == 0 {
                    let sig = if immediate_kill {
                        libc::SIGKILL
                    } else {
                        libc::SIGTERM
                    };
                    let _ = libc::kill(-pgid, sig);
                    if !immediate_kill {
                        let _ = std::thread::Builder::new()
                            .name("lattice-seat-pgid-reap".to_string())
                            .spawn(move || {
                                std::thread::sleep(Duration::from_millis(250));
                                if libc::kill(-pgid, 0) == 0 {
                                    let _ = libc::kill(-pgid, libc::SIGKILL);
                                }
                            });
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = immediate_kill;
        }
    }
}

impl Drop for ChildProcessGroupGuard {
    fn drop(&mut self) {
        self.reap_process_group(true);
    }
}

fn build_sandboxed_tokio_command(
    inv: &AdapterInvocation,
    program: &Path,
    args: &[std::ffi::OsString],
) -> Result<Command, AdapterError> {
    let pol_opt = if inv.is_orchestrator {
        None
    } else {
        inv.sandbox
            .as_ref()
            .filter(|p| p.mode != lattice_sandbox::SandboxMode::Off)
            .map(|p| enrich_sandbox_policy_for_harness(p, program))
    };

    let (cmd_prog, cmd_args, apply_seccomp, fallback_landlock_policy) =
        if let Some(ref pol) = pol_opt {
            let wrapped = lattice_sandbox::wrap_command(pol, program, args).map_err(|e| {
                AdapterError::ExecutionFailed {
                    code: None,
                    message: format!("OS sandbox failed closed: {e}"),
                }
            })?;
            let fallback_ll = if !wrapped.enforced {
                Some(pol.clone())
            } else {
                None
            };
            // Only attach pre_exec seccomp when NOT launching bwrap itself (bwrap calls mount()).
            let use_pre_exec_seccomp = !wrapped.enforced;
            (wrapped.program, wrapped.args, use_pre_exec_seccomp, fallback_ll)
        } else {
            (program.to_path_buf(), args.to_vec(), false, None)
        };

    let mut cmd = Command::new(&cmd_prog);
    cmd.args(&cmd_args);
    // Isolate every seat subprocess into its own process group so `ChildProcessGroupGuard`
    // reaps the entire descendant tree on completion, timeout, or cancellation.
    #[cfg(unix)]
    cmd.process_group(0);
    // Ensure cancelled/dropped seat futures immediately terminate bwrap / headless harness children
    // instead of leaving hanging seat agent processes alive after bundle.cancel or bundle.delete.
    cmd.kill_on_drop(true);

    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    if apply_seccomp || fallback_landlock_policy.is_some() {
        let ll_pol = fallback_landlock_policy;
        let strict = pol_opt
            .as_ref()
            .is_some_and(|p| p.mode == lattice_sandbox::SandboxMode::Strict);
        unsafe {
            cmd.pre_exec(move || {
                if let Some(ref pol) = ll_pol
                    && let Err(e) = lattice_sandbox::apply_landlock_self(pol)
                    && strict
                {
                    return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e));
                }
                if apply_seccomp
                    && let Err(e) = lattice_sandbox::apply_seccomp_anti_escape_filter()
                    && strict
                {
                    return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        let _ = (apply_seccomp, fallback_landlock_policy);
    }

    Ok(cmd)
}

/// Built-in OpenCode adapter (`opencode v2.0.21+` — Spike C verified, with live tool-call activity
/// and endpoint/provider routing).
async fn run_opencode(
    inv: &AdapterInvocation,
    resolved: &ResolvedHarnessConfig,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let t0 = Instant::now();
    let opencode_bin = resolve_harness_program_path("opencode");
    let mut oc_args: Vec<std::ffi::OsString> = vec![
        "run".into(),
        "--standalone".into(),
        "--auto".into(),
        "--archived".into(),
        "--format".into(),
        "json".into(),
    ];
    if let Some(sid) = inv
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_cli_value(s))
    {
        oc_args.push("--session".into());
        oc_args.push(sid.into());
    }
    if let Some(mut m) = effective_model(inv.model.as_deref(), resolved).or_else(configured_opencode_default_model) {
        if let Some(effort) = inv
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|e| *e != "default" && is_safe_cli_value(e))
            && !m.contains('#')
        {
            m.push('#');
            m.push_str(effort);
        }
        oc_args.push("--model".into());
        oc_args.push(m.into());
    }
    for a in &resolved.extra_args {
        if !a.is_empty() && a.as_str() != "--" && !a.bytes().any(|b| b < 0x20 || b == 0x7f) {
            oc_args.push(a.into());
        }
    }
    // Deliver the prompt via stdin instead of argv so `/proc/<pid>/cmdline` stays tiny and
    // agents running `pkill -f <server.py|dir>` can NEVER accidentally SIGTERM (exit=143)
    // themselves, sibling Seat Agents, or their controller!

    let mut cmd = build_sandboxed_tokio_command(inv, &opencode_bin, &oc_args)?;
    for s in SENSITIVE_DAEMON_ENV_VARS {
        cmd.env_remove(s);
    }
    if !inv.is_orchestrator {
        cmd.env_remove("LATTICE_CONTROL_TOKEN");
    }
    cmd.env("SHELL", lattice_core::default_bash_path());
    for (k, v) in &inv.extra_env {
        cmd.env(k, v);
    }
    let mut env_set = HashMap::new();
    let mut env_remove = Vec::new();
    collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
    for k in &env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &env_set {
        cmd.env(k, v);
    }
    cmd.current_dir(&inv.cwd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(mut child_stdin) = child.stdin.take() {
        let prompt_bytes = inv.prompt.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = child_stdin.write_all(&prompt_bytes).await;
            let _ = child_stdin.shutdown().await;
        });
    }
    let mut pg_guard = ChildProcessGroupGuard::from_child(&child);
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        let mut r = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = r.next_line().await {
            if buf.len() < 1024 {
                buf.push_str(&l);
                buf.push('\n');
            }
        }
        buf
    });
    let mut lines = BufReader::new(stdout).lines();

    let mut session_id = inv.resume_session_id.clone();
    let mut registered_live_attach = false;
    if let Some(ref sid) = session_id {
        registered_live_attach = true;
        let mut attach_env = inv.extra_env.clone();
        for (k, v) in &env_set {
            attach_env.insert(k.clone(), v.clone());
        }
        pty.set_seat_attach_spec(
            &inv.seat_id,
            lattice_pty::LiveSeatAttachSpec {
                program: opencode_bin.to_string_lossy().to_string(),
                args: vec!["--standalone".to_string(), "--session".to_string(), sid.clone()],
                cwd: inv.cwd.clone(),
                env: attach_env,
            },
        );
    }
    let mut assistant_text = String::new();
    let mut saw_step_finish = false;
    let mut in_tok: Option<u64> = None;
    let mut out_tok: Option<u64> = None;
    let mut cost_usd: Option<f64> = None;
    let mut tool_calls: u64 = 0;
    let mut tool_breakdown: HashMap<String, u64> = HashMap::new();

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(ev) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if session_id.is_none() {
            session_id = ev
                .get("sessionID")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| is_safe_cli_value(s))
                .map(String::from);
        }
        if !registered_live_attach
            && let Some(ref sid) = session_id
        {
            registered_live_attach = true;
            let mut attach_env = inv.extra_env.clone();
            for (k, v) in &env_set {
                attach_env.insert(k.clone(), v.clone());
            }
            pty.set_seat_attach_spec(
                &inv.seat_id,
                lattice_pty::LiveSeatAttachSpec {
                    program: opencode_bin.to_string_lossy().to_string(),
                    args: vec!["--standalone".to_string(), "--session".to_string(), sid.clone()],
                    cwd: inv.cwd.clone(),
                    env: attach_env,
                },
            );
        }
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("step_start") => {
                if let Some(act) = &inv.activity {
                    act.record(&inv.seat_id, "thinking", "reasoning", "opencode reasoning...");
                }
            }
            Some("tool_use") | Some("tool_call") | Some("tool") => {
                let tool = ev["part"]["tool"]
                    .as_str()
                    .or_else(|| ev["tool"].as_str())
                    .unwrap_or("tool");
                let input_preview = ev["part"]["state"]["input"]["command"]
                    .as_str()
                    .or_else(|| ev["part"]["state"]["title"].as_str())
                    .unwrap_or(tool);
                let tk = if input_preview.contains("lattice ") {
                    "lattice"
                } else if tool.contains("bash") || tool.contains("shell") {
                    "bash"
                } else if tool.contains("edit") || tool.contains("write") {
                    "edit"
                } else if tool.contains("read") || tool.contains("grep") || tool.contains("glob") {
                    "search"
                } else {
                    "tool"
                };
                tool_calls += 1;
                *tool_breakdown.entry(tk.to_string()).or_insert(0) += 1;
                if let Some(act) = &inv.activity {
                    act.record(&inv.seat_id, "tool", tk, input_preview.to_string());
                }
                pty.feed_virtual(
                    &inv.seat_id,
                    format!("\x1b[33m[tool:{tk}] {input_preview}\x1b[0m\r\n").as_bytes(),
                );
            }
            Some("text") => {
                if let Some(txt) = ev["part"]["text"].as_str() {
                    if !assistant_text.is_empty() {
                        assistant_text.push('\n');
                    }
                    assistant_text.push_str(txt);
                    if let Some(act) = &inv.activity {
                        act.record(&inv.seat_id, "writing", "reply", "emitting response");
                    }
                    pty.feed_virtual(
                        &inv.seat_id,
                        format!("{}\r\n", txt.replace('\n', "\r\n")).as_bytes(),
                    );
                }
            }
            Some("step_finish") => {
                saw_step_finish = true;
                cost_usd = ev["part"]["cost"].as_f64();
                in_tok = ev["part"]["tokens"]["input"].as_u64();
                out_tok = ev["part"]["tokens"]["output"].as_u64();
            }
            _ => {}
        }
    }

    let status = child.wait().await?;
    pg_guard.reap_process_group(false);
    let stderr_out = stderr_task.await.unwrap_or_default();
    let latency_ms = t0.elapsed().as_millis() as u64;
    if !status.success() {
        return Err(AdapterError::ExecutionFailed {
            code: status.code(),
            message: format!("opencode exited with status {status}: {}", stderr_out.trim()),
        });
    }

    // Spike C verified quirk: reconcile missing trailing step_finish via `opencode session export`
    if !saw_step_finish
        && let Some(sid) = session_id.as_deref().filter(|s| is_safe_cli_value(s))
    {
        let mut exp_cmd = Command::new(&opencode_bin);
        exp_cmd.kill_on_drop(true);
        for s in SENSITIVE_DAEMON_ENV_VARS {
            exp_cmd.env_remove(s);
        }
        if !inv.is_orchestrator {
            exp_cmd.env_remove("LATTICE_CONTROL_TOKEN");
        }
        if let Ok(exp) = exp_cmd
            .current_dir(&inv.cwd)
            .args(["session", "export", "--", sid])
            .output()
            .await
            && exp.status.success()
            && let Ok(parsed) = serde_json::from_slice::<Value>(&exp.stdout)
        {
            cost_usd = parsed["info"]["cost"].as_f64();
            in_tok = parsed["info"]["tokens"]["input"].as_u64();
            out_tok = parsed["info"]["tokens"]["output"].as_u64();
        }
    }

    let outcome = classify_structured_directives(&assistant_text);
    Ok(AdapterTurnResult {
        outcome,
        assistant_text,
        native_session_id: session_id,
        metrics: TurnMetrics {
            latency_ms,
            input_tokens: in_tok,
            output_tokens: out_tok,
            cached_input_tokens: None,
            tool_calls,
            tool_breakdown,
            cost_usd,
        },
        cumulative_tokens: None,
        warnings: vec![],
        emitted_outputs: serde_json::Map::new(),
    })
}

fn agy_brain_root() -> PathBuf {
    if let Ok(d) = std::env::var("ANTIGRAVITY_APP_DATA_DIR")
        && !d.trim().is_empty()
    {
        return PathBuf::from(d).join("brain");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home)
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
}

/// Scans recently modified Antigravity CLI brain conversations to find the `transcript.jsonl`
/// whose `USER_INPUT` contains `marker`.
fn find_agy_transcript_for_marker(
    root: &Path,
    marker: &str,
    started_sys: std::time::SystemTime,
) -> Option<(String, PathBuf)> {
    let entries = fs::read_dir(root).ok()?;
    let mut candidates: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let conv_id = entry.file_name().to_string_lossy().to_string();
        let transcript = dir.join(".system_generated").join("logs").join("transcript.jsonl");
        let Ok(meta) = fs::metadata(&transcript) else {
            continue;
        };
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if mtime >= started_sys {
            candidates.push((mtime, conv_id, transcript));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, conv_id, path) in candidates {
        if let Ok(raw) = fs::read_to_string(&path)
            && raw.contains(marker)
        {
            return Some((conv_id, path));
        }
    }
    None
}

struct AgyTranscriptState {
    completed: bool,
    assistant_text: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    tool_calls: u64,
    tool_breakdown: HashMap<String, u64>,
    last_tool_name: Option<String>,
}

fn parse_agy_transcript_for_marker(path: &Path, marker: &str) -> AgyTranscriptState {
    let mut st = AgyTranscriptState {
        completed: false,
        assistant_text: String::new(),
        input_tokens: None,
        output_tokens: None,
        cached_input_tokens: None,
        tool_calls: 0,
        tool_breakdown: HashMap::new(),
        last_tool_name: None,
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return st;
    };
    let mut after_marker = false;
    let mut sum_in: u64 = 0;
    let mut sum_out: u64 = 0;
    let mut sum_cache: u64 = 0;
    for line in raw.lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ev_type = ev["type"].as_str().unwrap_or("");
        if ev_type == "USER_INPUT" {
            if ev["content"].as_str().is_some_and(|c| c.contains(marker)) {
                after_marker = true;
            }
            continue;
        }
        if !after_marker {
            continue;
        }
        if ev_type == "PLANNER_RESPONSE" {
            if let Some(n) = ev["input_tokens"].as_u64() {
                sum_in = sum_in.saturating_add(n);
            }
            if let Some(n) = ev["output_tokens"].as_u64() {
                sum_out = sum_out.saturating_add(n);
            }
            if let Some(n) = ev["cache_read_tokens"].as_u64() {
                sum_cache = sum_cache.saturating_add(n);
            }
            let tcs = ev["tool_calls"].as_array();
            let tc_count = tcs.map(|a| a.len()).unwrap_or(0);
            if let Some(arr) = tcs {
                for tc in arr {
                    let name = tc["name"].as_str().unwrap_or("tool");
                    let tk = if name.contains("command") || name.contains("bash") {
                        "bash"
                    } else if name.contains("write") || name.contains("edit") || name.contains("replace") {
                        "edit"
                    } else if name.contains("read") || name.contains("view") || name.contains("grep") || name.contains("find") {
                        "search"
                    } else {
                        "tool"
                    };
                    st.tool_calls += 1;
                    *st.tool_breakdown.entry(tk.to_string()).or_insert(0) += 1;
                    st.last_tool_name = Some(name.to_string());
                }
            }
            let status = ev["status"].as_str().unwrap_or("");
            let content = ev["content"].as_str().unwrap_or("").trim();
            if status == "DONE" && tc_count == 0 && !content.is_empty() {
                st.assistant_text = content.to_string();
                st.completed = true;
            }
        }
    }
    if sum_in > 0 {
        st.input_tokens = Some(sum_in);
    }
    if sum_out > 0 {
        st.output_tokens = Some(sum_out);
    }
    if sum_cache > 0 {
        st.cached_input_tokens = Some(sum_cache);
    }
    st
}

struct AgyPtyCleanupGuard {
    pty: PtyManager,
    seat_id: String,
    active: bool,
}

impl Drop for AgyPtyCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            self.pty.stop_viewer_pty(&self.seat_id, 1);
        }
    }
}

/// Runs Antigravity CLI (`agy`) as a real interactive PTY Seat Agent (`agy -i`), connecting to
/// the shared CLI server in <2s (avoiding cold MCP init hangs), streaming the real live `agy`
/// TUI directly on seat attach, watching `transcript.jsonl` for exact completion & tokens,
/// and terminating cleanly on completion/cancellation with zero leaked processes.
async fn run_agy(
    inv: &AdapterInvocation,
    resolved: &ResolvedHarnessConfig,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let t0 = Instant::now();
    let started_sys = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(3))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);

    let marker = format!("lattice-turn:{}:{}", inv.seat_id, inv.instance_id);
    let tagged_prompt = format!("[{marker}]\n{}", inv.prompt);

    let read_only = matches!(inv.workspace_mode.as_str(), "read_only" | "shared_read_only");
    let mut args: Vec<String> = Vec::new();
    if !read_only {
        args.push("--dangerously-skip-permissions".to_string());
        args.push("--mode".to_string());
        args.push("auto".to_string());
    }
    if let Some(sid) = inv
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_cli_value(s))
    {
        args.push("--conversation".to_string());
        args.push(sid.to_string());
    }
    if let Some(m) = effective_model(inv.model.as_deref(), resolved) {
        args.push("--model".to_string());
        args.push(m);
    }
    if let Some(e) = inv
        .reasoning_effort
        .as_deref()
        .or(resolved.reasoning_effort.as_deref())
        .map(str::trim)
        .filter(|e| *e != "default" && is_safe_cli_value(e))
    {
        args.push("--effort".to_string());
        args.push(e.to_string());
    }
    for a in &resolved.extra_args {
        if !a.is_empty() && a.as_str() != "--" && !a.bytes().any(|b| b < 0x20 || b == 0x7f) {
            args.push(a.clone());
        }
    }
    args.push("-i".to_string());
    args.push(tagged_prompt);

    let mut env_set = HashMap::new();
    let mut env_remove: Vec<String> = SENSITIVE_DAEMON_ENV_VARS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    // Scrub inherited Antigravity parent-conversation env vars so child `agy` seat agents
    // create their own isolated conversation cleanly instead of binding to the parent session.
    for k in [
        "ANTIGRAVITY_CONVERSATION_ID",
        "ANTIGRAVITY_ROOT_CONVERSATION_ID",
        "ANTIGRAVITY_TRAJECTORY_ID",
        "ANTIGRAVITY_LS_ADDRESS",
        "ANTIGRAVITY_CSRF_TOKEN",
        "ANTIGRAVITY_PROJECT_ID",
        "ANTIGRAVITY_AGENT",
        "ANTIGRAVITY_SOURCE_METADATA",
    ] {
        env_remove.push(k.to_string());
    }
    if !inv.is_orchestrator {
        env_remove.push("LATTICE_CONTROL_TOKEN".to_string());
    }
    env_set.insert(
        "SHELL".to_string(),
        lattice_core::default_bash_path().to_string(),
    );
    for (k, v) in &inv.extra_env {
        env_set.insert(k.clone(), v.clone());
    }
    collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);

    let pty_clone = pty.clone();
    let spec = PtySpawnSpec {
        seat_id: inv.seat_id.clone(),
        program: resolve_harness_program_str("agy"),
        args,
        cwd: inv.cwd.clone(),
        cols: 110,
        rows: 32,
        env: env_set,
        env_remove,
        sandbox: if inv.is_orchestrator {
            None
        } else {
            inv.sandbox.clone()
        },
    };
    tokio::task::spawn_blocking(move || pty_clone.spawn(spec))
        .await
        .map_err(|e| AdapterError::ExecutionFailed {
            code: None,
            message: format!("failed to join agy PTY spawn task: {e}"),
        })?
        .map_err(|e| AdapterError::ExecutionFailed {
            code: None,
            message: format!("failed to spawn live agy PTY: {e}"),
        })?;

    let mut cleanup = AgyPtyCleanupGuard {
        pty: pty.clone(),
        seat_id: inv.seat_id.clone(),
        active: true,
    };

    let brain_root = agy_brain_root();
    let mut matched: Option<(String, PathBuf)> = inv
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_cli_value(s))
        .map(|cid| {
            (
                cid.to_string(),
                brain_root
                    .join(cid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl"),
            )
        });
    let mut auto_trusted = false;
    let mut last_tool_seen: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(15 * 60);

    loop {
        if Instant::now() >= deadline {
            return Err(AdapterError::ExecutionFailed {
                code: None,
                message: "agy timed out after 900s".to_string(),
            });
        }

        // Auto-confirm workspace trust dialog if `agy` opened in a new untrusted directory
        if !auto_trusted
            && t0.elapsed() < Duration::from_secs(20)
            && let Ok((snap, _)) = pty.snapshot(&inv.seat_id)
        {
            let screen_txt: String = snap
                .grid
                .iter()
                .map(|row| row.iter().map(|c| c.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            if screen_txt.contains("Do you trust the contents of this project?")
                || screen_txt.contains("Yes, I trust this folder")
            {
                let _ = pty.write_input(&inv.seat_id, b"\r");
                auto_trusted = true;
            }
        }

        if matched.is_none() {
            matched = find_agy_transcript_for_marker(&brain_root, &marker, started_sys);
        }

        if let Some((ref conv_id, ref tpath)) = matched {
            let st = parse_agy_transcript_for_marker(tpath, &marker);
            if st.last_tool_name != last_tool_seen
                && let Some(ref tn) = st.last_tool_name
            {
                last_tool_seen = Some(tn.clone());
                if let Some(act) = &inv.activity {
                    act.record(&inv.seat_id, "tool", "tool", tn.clone());
                }
            }
            if st.completed {
                let latency_ms = t0.elapsed().as_millis() as u64;
                // Snapshot final Antigravity TUI screen and terminate child process cleanly (0 leaks!)
                cleanup.active = false;
                pty.stop_viewer_pty(&inv.seat_id, 0);
                let outcome = classify_structured_directives(&st.assistant_text);
                return Ok(AdapterTurnResult {
                    outcome,
                    assistant_text: st.assistant_text,
                    native_session_id: Some(conv_id.clone()),
                    metrics: TurnMetrics {
                        latency_ms,
                        input_tokens: st.input_tokens,
                        output_tokens: st.output_tokens,
                        cached_input_tokens: st.cached_input_tokens,
                        tool_calls: st.tool_calls,
                        tool_breakdown: st.tool_breakdown,
                        cost_usd: None,
                    },
                    cumulative_tokens: None,
                    warnings: vec![],
                    emitted_outputs: serde_json::Map::new(),
                });
            }
        }

        if !pty.is_alive(&inv.seat_id) {
            if let Some((ref conv_id, ref tpath)) = matched {
                let st = parse_agy_transcript_for_marker(tpath, &marker);
                if !st.assistant_text.is_empty() {
                    cleanup.active = false;
                    let outcome = classify_structured_directives(&st.assistant_text);
                    return Ok(AdapterTurnResult {
                        outcome,
                        assistant_text: st.assistant_text,
                        native_session_id: Some(conv_id.clone()),
                        metrics: TurnMetrics {
                            latency_ms: t0.elapsed().as_millis() as u64,
                            input_tokens: st.input_tokens,
                            output_tokens: st.output_tokens,
                            cached_input_tokens: st.cached_input_tokens,
                            tool_calls: st.tool_calls,
                            tool_breakdown: st.tool_breakdown,
                            cost_usd: None,
                        },
                        cumulative_tokens: None,
                        warnings: vec![],
                        emitted_outputs: serde_json::Map::new(),
                    });
                }
            }
            cleanup.active = false;
            return Err(AdapterError::ExecutionFailed {
                code: None,
                message: "agy PTY exited before producing a final response".to_string(),
            });
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Generic non-interactive CLI adapter for all installed coding harnesses
/// (`claude`, `grok`, `cursor-agent`, `gemini`, `amp`, `aider`, `goose`, or any custom
/// executable on `PATH`) with live NDJSON streaming, on-demand interactive TUI attach,
/// and subscription/endpoint routing.
async fn run_generic_cli_harness(
    inv: &AdapterInvocation,
    resolved: &ResolvedHarnessConfig,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let t0 = Instant::now();
    let bin = resolved.provider.as_str();
    let bin_path = resolve_harness_program_path(bin);

    let effort_val = inv
        .reasoning_effort
        .as_deref()
        .or(resolved.reasoning_effort.as_deref())
        .map(str::trim)
        .filter(|e| *e != "default" && is_safe_cli_value(e));
    let safe_resume_id = inv
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| is_safe_cli_value(s));
    let safe_extra_args: Vec<&String> = resolved
        .extra_args
        .iter()
        .filter(|a| !a.is_empty() && a.as_str() != "--" && !a.bytes().any(|b| b < 0x20 || b == 0x7f))
        .collect();

    let read_only = matches!(inv.workspace_mode.as_str(), "read_only" | "shared_read_only");
    let is_stream_json = matches!(bin, "claude" | "grok" | "cursor-agent");
    let mut pipe_prompt_stdin = false;
    let mut cli_args: Vec<std::ffi::OsString> = Vec::new();
    match bin {
        "claude" => {
            cli_args.extend([
                "-p".into(),
                "--verbose".into(),
                "--output-format".into(),
                "stream-json".into(),
            ]);
            if !read_only {
                cli_args.push("--dangerously-skip-permissions".into());
            }
            if let Some(sid) = safe_resume_id {
                cli_args.extend(["--resume".into(), sid.into()]);
            }
            if let Some(m) = effective_model(inv.model.as_deref(), resolved) {
                cli_args.extend(["--model".into(), m.into()]);
            }
            if let Some(e) = effort_val {
                cli_args.extend(["--effort".into(), e.into()]);
            }
            for a in &safe_extra_args {
                cli_args.push((*a).into());
            }
            pipe_prompt_stdin = true;
        }
        "grok" | "cursor-agent" => {
            cli_args.extend(["--output-format".into(), "stream-json".into()]);
            if !read_only {
                cli_args.push("--always-approve".into());
            }
            cli_args.extend(["--cwd".into(), inv.cwd.as_os_str().to_os_string()]);
            if let Some(sid) = safe_resume_id {
                cli_args.extend(["--resume".into(), sid.into()]);
            }
            if let Some(m) = effective_model(inv.model.as_deref(), resolved) {
                cli_args.extend(["--model".into(), m.into()]);
            }
            if let Some(e) = effort_val {
                cli_args.extend(["--reasoning-effort".into(), e.into()]);
            }
            for a in &safe_extra_args {
                cli_args.push((*a).into());
            }
            cli_args.extend(["-p".into(), "-".into()]);
            pipe_prompt_stdin = true;
        }
        _ => {
            if let Some(m) = effective_model(inv.model.as_deref(), resolved) {
                cli_args.extend(["--model".into(), m.into()]);
            }
            for a in &safe_extra_args {
                cli_args.push((*a).into());
            }
            cli_args.extend(["--".into(), inv.prompt.clone().into()]);
        }
    }

    let mut cmd = build_sandboxed_tokio_command(inv, &bin_path, &cli_args)?;
    for s in SENSITIVE_DAEMON_ENV_VARS {
        cmd.env_remove(s);
    }
    if !inv.is_orchestrator {
        cmd.env_remove("LATTICE_CONTROL_TOKEN");
    }
    cmd.env("SHELL", lattice_core::default_bash_path());
    for (k, v) in &inv.extra_env {
        cmd.env(k, v);
    }
    let mut env_set = HashMap::new();
    let mut env_remove = Vec::new();
    collect_endpoint_env_for_provider(resolved, &mut env_set, &mut env_remove);
    for k in &env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &env_set {
        cmd.env(k, v);
    }
    cmd.current_dir(&inv.cwd);

    cmd.stdin(if pipe_prompt_stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    if pipe_prompt_stdin
        && let Some(mut child_stdin) = child.stdin.take()
    {
        let prompt_bytes = inv.prompt.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = child_stdin.write_all(&prompt_bytes).await;
            let _ = child_stdin.shutdown().await;
        });
    }
    let mut pg_guard = ChildProcessGroupGuard::from_child(&child);

    if is_stream_json {
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            let mut r = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = r.next_line().await {
                if buf.len() < 1024 {
                    buf.push_str(&l);
                    buf.push('\n');
                }
            }
            buf
        });
        let mut lines = BufReader::new(stdout).lines();
        let mut native_session_id = inv.resume_session_id.clone();
        let mut registered_live_attach = false;
        let mut assistant_text = String::new();
        let mut result_text: Option<String> = None;
        let mut input_tokens: Option<u64> = None;
        let mut output_tokens: Option<u64> = None;
        let mut cached_input_tokens: Option<u64> = None;
        let mut cost_usd: Option<f64> = None;
        let mut tool_calls: u64 = 0;
        let mut tool_breakdown: HashMap<String, u64> = HashMap::new();

        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(ev) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if native_session_id.is_none() {
                native_session_id = ev["session_id"]
                    .as_str()
                    .or_else(|| ev["conversation_id"].as_str())
                    .or_else(|| ev["sessionId"].as_str())
                    .map(str::trim)
                    .filter(|s| is_safe_cli_value(s))
                    .map(String::from);
            }
            if !registered_live_attach
                && let Some(ref sid) = native_session_id
            {
                registered_live_attach = true;
                let mut attach_env = inv.extra_env.clone();
                for (k, v) in &env_set {
                    attach_env.insert(k.clone(), v.clone());
                }
                let attach_args = match bin {
                    "claude" => {
                        let mut a = vec!["--resume".to_string(), sid.clone()];
                        if !read_only {
                            a.push("--dangerously-skip-permissions".to_string());
                        }
                        a
                    }
                    _ => {
                        let mut a = vec![
                            "--resume".to_string(),
                            sid.clone(),
                            "--cwd".to_string(),
                            inv.cwd.display().to_string(),
                        ];
                        if !read_only {
                            a.push("--always-approve".to_string());
                        }
                        a
                    }
                };
                pty.set_seat_attach_spec(
                    &inv.seat_id,
                    lattice_pty::LiveSeatAttachSpec {
                        program: bin_path.to_string_lossy().to_string(),
                        args: attach_args,
                        cwd: inv.cwd.clone(),
                        env: attach_env,
                    },
                );
            }
            match ev["type"].as_str().unwrap_or("") {
                "assistant" => {
                    if let Some(parts) = ev["message"]["content"].as_array() {
                        for part in parts {
                            match part["type"].as_str().unwrap_or("") {
                                "text" => {
                                    if let Some(t) = part["text"].as_str()
                                        && !t.is_empty()
                                    {
                                        if !assistant_text.is_empty() {
                                            assistant_text.push('\n');
                                        }
                                        assistant_text.push_str(t);
                                        pty.feed_virtual(
                                            &inv.seat_id,
                                            format!("{}\r\n", t.replace('\n', "\r\n")).as_bytes(),
                                        );
                                    }
                                }
                                "tool_use" => {
                                    let tname = part["name"].as_str().unwrap_or("tool");
                                    let tk = if tname.eq_ignore_ascii_case("bash") {
                                        "bash"
                                    } else if tname.eq_ignore_ascii_case("edit")
                                        || tname.eq_ignore_ascii_case("write")
                                    {
                                        "edit"
                                    } else {
                                        "tool"
                                    };
                                    tool_calls += 1;
                                    *tool_breakdown.entry(tk.to_string()).or_insert(0) += 1;
                                    if let Some(act) = &inv.activity {
                                        act.record(&inv.seat_id, "tool", tk, tname.to_string());
                                    }
                                    pty.feed_virtual(
                                        &inv.seat_id,
                                        format!("\x1b[33m[tool:{tname}]\x1b[0m\r\n").as_bytes(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "result" => {
                    if let Some(r) = ev["result"].as_str()
                        && !r.is_empty()
                    {
                        result_text = Some(r.to_string());
                    }
                    let u = &ev["usage"];
                    input_tokens = u["input_tokens"]
                        .as_u64()
                        .or_else(|| u["inputTokens"].as_u64())
                        .or(input_tokens);
                    output_tokens = u["output_tokens"]
                        .as_u64()
                        .or_else(|| u["outputTokens"].as_u64())
                        .or(output_tokens);
                    cached_input_tokens = u["cache_read_input_tokens"]
                        .as_u64()
                        .or_else(|| u["cacheReadTokens"].as_u64())
                        .or(cached_input_tokens);
                    cost_usd = ev["total_cost_usd"]
                        .as_f64()
                        .or_else(|| ev["cost_usd"].as_f64())
                        .or(cost_usd);
                }
                _ => {}
            }
        }

        let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
            .await
            .map_err(|_| AdapterError::ExecutionFailed {
                code: None,
                message: format!("{bin} timed out waiting for exit"),
            })??;
        let stderr_txt = stderr_task.await.unwrap_or_default();
        pg_guard.reap_process_group(false);
        let latency_ms = t0.elapsed().as_millis() as u64;
        if !status.success() && result_text.is_none() && assistant_text.is_empty() {
            return Err(AdapterError::ExecutionFailed {
                code: status.code(),
                message: format!("{bin} exited with {status}: {}", stderr_txt.trim()),
            });
        }
        let final_text = result_text.unwrap_or(assistant_text);
        let outcome = classify_structured_directives(&final_text);
        return Ok(AdapterTurnResult {
            outcome,
            assistant_text: final_text,
            native_session_id,
            metrics: TurnMetrics {
                latency_ms,
                input_tokens,
                output_tokens,
                cached_input_tokens,
                tool_calls,
                tool_breakdown,
                cost_usd,
            },
            cumulative_tokens: None,
            warnings: vec![],
            emitted_outputs: serde_json::Map::new(),
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    const MAX_HARNESS_IO_BYTES: usize = 8 * 1024 * 1024;
    let read_capped = |pipe: Option<tokio::process::ChildStdout>| async move {
        let mut buf = Vec::new();
        if let Some(mut r) = pipe {
            let mut limited = tokio::io::AsyncReadExt::take(&mut r, MAX_HARNESS_IO_BYTES as u64);
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut buf).await;
        }
        buf
    };
    let read_capped_err = |pipe: Option<tokio::process::ChildStderr>| async move {
        let mut buf = Vec::new();
        if let Some(mut r) = pipe {
            let mut limited = tokio::io::AsyncReadExt::take(&mut r, MAX_HARNESS_IO_BYTES as u64);
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut buf).await;
        }
        buf
    };
    let run_timeout = Duration::from_secs(15 * 60);
    let (status, stdout_bytes, stderr_bytes) = tokio::time::timeout(run_timeout, async {
        let (so, se, st) = tokio::join!(
            read_capped(stdout_pipe.take()),
            read_capped_err(stderr_pipe.take()),
            child.wait()
        );
        st.map(|s| (s, so, se))
    })
    .await
    .map_err(|_| AdapterError::ExecutionFailed {
        code: None,
        message: format!("{bin} timed out after 900s"),
    })??;
    pg_guard.reap_process_group(false);
    let latency_ms = t0.elapsed().as_millis() as u64;
    let stdout_txt = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr_txt = String::from_utf8_lossy(&stderr_bytes).to_string();
    if !status.success() {
        if !stdout_txt.is_empty() {
            pty.feed_virtual(&inv.seat_id, stdout_txt.replace('\n', "\r\n").as_bytes());
        }
        return Err(AdapterError::ExecutionFailed {
            code: status.code(),
            message: format!("{bin} exited with {status}: {}", stderr_txt.trim()),
        });
    }

    let assistant_text = stdout_txt;
    let native_session_id = inv.resume_session_id.clone();
    let input_tokens: Option<u64> = None;
    let output_tokens: Option<u64> = None;
    let cached_input_tokens: Option<u64> = None;
    let cost_usd: Option<f64> = None;

    if !assistant_text.is_empty() {
        pty.feed_virtual(&inv.seat_id, assistant_text.replace('\n', "\r\n").as_bytes());
    }
    let outcome = classify_structured_directives(&assistant_text);
    Ok(AdapterTurnResult {
        outcome,
        assistant_text,
        native_session_id,
        metrics: TurnMetrics {
            latency_ms,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            tool_calls: 0,
            tool_breakdown: HashMap::new(),
            cost_usd,
        },
        cumulative_tokens: None,
        warnings: Vec::new(),
        emitted_outputs: serde_json::Map::new(),
    })
}

/// Deterministic offline adapter for fast acceptance tests (`AT-01`–`AT-10`) and animated demos.
async fn run_mock(
    inv: &AdapterInvocation,
    pty: &PtyManager,
) -> Result<AdapterTurnResult, AdapterError> {
    let t0 = Instant::now();
    fs::create_dir_all(&inv.artifacts_dir)?;

    let step_delay_ms: u64 = std::env::var("LATTICE_MOCK_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    // Emit realistic multi-tool-call live activity phases so graph animations showcase per-tool transitions!
    let phases: &[(&str, &str, &str)] = if inv.is_orchestrator {
        &[
            ("tool", "lattice", "lattice bundle list"),
            ("thinking", "reasoning", "matching registered Agent Bundle"),
            ("writing", "reply", "composing orchestrator response"),
        ]
    } else if inv.workspace_mode == "isolated_worktree" {
        &[
            ("tool", "search", "inspecting worktree files"),
            ("tool", "edit", "patching source in isolated worktree"),
            ("tool", "bash", "git commit & running targeted tests"),
        ]
    } else {
        &[
            ("tool", "search", "scanning repository read-only"),
            ("thinking", "reasoning", "synthesizing evidence"),
            ("writing", "reply", "writing structured output"),
        ]
    };

    for (phase, kind, detail) in phases {
        if let Some(act) = &inv.activity {
            act.record(&inv.seat_id, phase, kind, *detail);
        }
        pty.feed_virtual(
            &inv.seat_id,
            format!("\x1b[33m[mock:{kind}] {detail}\x1b[0m\r\n").as_bytes(),
        );
        if step_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(step_delay_ms)).await;
        }
    }

    let p_lower = inv.prompt.to_lowercase();
    if p_lower.contains("mock:clarify") && !p_lower.contains("escalation_answer:") {
        let q = format!("Step '{}' needs clarification before proceeding.", inv.step_id);
        pty.feed_virtual(&inv.seat_id, format!("[mock] CLARIFY: {q}\r\n").as_bytes());
        return Ok(AdapterTurnResult {
            outcome: AdapterOutcome::ClarificationNeeded { question: q.clone() },
            assistant_text: format!("LATTICE_CLARIFY: {q}"),
            native_session_id: Some(format!("mock_sess_{}", inv.seat_id)),
            metrics: TurnMetrics {
                latency_ms: t0.elapsed().as_millis() as u64,
                input_tokens: Some(120),
                output_tokens: Some(25),
                cached_input_tokens: None,
                tool_calls: 1,
                tool_breakdown: HashMap::from([("search".to_string(), 1)]),
                cost_usd: Some(0.0),
            },
            cumulative_tokens: None,
            warnings: vec![],
            emitted_outputs: serde_json::Map::new(),
        });
    }

    let is_review_step = inv.step_id == "review" || inv.role == "reviewer";
    let mut reject_marker =
        p_lower.contains(&format!("mock:reject_step:{}", inv.step_id.to_lowercase()));
    if !reject_marker && is_review_step {
        if p_lower.contains("mock:reject_once") {
            reject_marker = true;
        } else if let Ok(entries) = fs::read_dir(&inv.artifacts_dir) {
            for ent in entries.flatten() {
                if let Ok(txt) = fs::read_to_string(ent.path())
                    && txt.to_lowercase().contains("mock:reject_once")
                {
                    reject_marker = true;
                    break;
                }
            }
        }
    }
    if reject_marker && inv.attempt_index == 1 {
        let fb = "Mock reviewer requested an additional unit test before acceptance.".to_string();
        pty.feed_virtual(&inv.seat_id, format!("[mock] REJECT: {fb}\r\n").as_bytes());
        return Ok(AdapterTurnResult {
            outcome: AdapterOutcome::Rejected {
                feedback: fb.clone(),
            },
            assistant_text: format!("LATTICE_REJECT: {fb}"),
            native_session_id: Some(format!("mock_sess_{}", inv.seat_id)),
            metrics: TurnMetrics {
                latency_ms: t0.elapsed().as_millis() as u64,
                input_tokens: Some(180),
                output_tokens: Some(40),
                cached_input_tokens: None,
                tool_calls: 2,
                tool_breakdown: HashMap::from([("read".to_string(), 1), ("bash".to_string(), 1)]),
                cost_usd: Some(0.0),
            },
            cumulative_tokens: None,
            warnings: vec![],
            emitted_outputs: serde_json::Map::new(),
        });
    }

    let mut emitted_outputs = serde_json::Map::new();
    let prompt_snippet: String = inv
        .prompt
        .lines()
        .find(|l| l.contains("Step ("))
        .or_else(|| inv.prompt.lines().next())
        .unwrap_or("")
        .chars()
        .take(240)
        .collect();
    let marker_echo = if p_lower.contains("mock:reject_once") {
        " [mock:reject_once]"
    } else {
        ""
    };
    let mut summary = if inv.is_orchestrator {
        format!(
            "[mock orchestrator] Ready! Received: {}",
            inv.prompt.lines().last().unwrap_or(&inv.prompt).chars().take(160).collect::<String>()
        )
    } else {
        format!(
            "[mock] Completed step '{}' (role='{}', attempt={}) — {}{}",
            inv.step_id, inv.role, inv.attempt_index, prompt_snippet, marker_echo
        )
    };

    if inv.workspace_mode == "isolated_worktree" && inv.cwd.join(".git").exists() {
        let file_name = format!(
            "lattice_{}_attempt_{}.txt",
            inv.seat_id.replace([':', '/'], "_"),
            inv.attempt_index
        );
        let file_path = inv.cwd.join(&file_name);
        fs::write(
            &file_path,
            format!("Change from {}\nPrompt: {}\n", inv.seat_id, inv.prompt),
        )?;
        let _ = std::process::Command::new("git")
            .args(["-C", inv.cwd.to_str().unwrap_or("."), "add", &file_name])
            .status();
        let _ = std::process::Command::new("git")
            .args([
                "-C",
                inv.cwd.to_str().unwrap_or("."),
                "-c",
                "user.name=Lattice Mock",
                "-c",
                "user.email=mock@lattice.dev",
                "commit",
                "-m",
                &format!("lattice({}): attempt {}", inv.step_id, inv.attempt_index),
            ])
            .output();
        if let Ok(sha_out) = std::process::Command::new("git")
            .args(["-C", inv.cwd.to_str().unwrap_or("."), "rev-parse", "HEAD"])
            .output()
            && sha_out.status.success()
        {
            let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
            emitted_outputs.insert("change_ref".into(), Value::String(sha.clone()));
            summary.push_str(&format!(" | committed {sha} ({file_name})"));
        }
    }

    pty.feed_virtual(&inv.seat_id, format!("{summary}\r\n").as_bytes());

    Ok(AdapterTurnResult {
        outcome: AdapterOutcome::Passed,
        assistant_text: summary,
        native_session_id: Some(format!("mock_sess_{}", inv.seat_id)),
        metrics: TurnMetrics {
            latency_ms: t0.elapsed().as_millis() as u64,
            input_tokens: Some(150),
            output_tokens: Some(45),
            cached_input_tokens: None,
            tool_calls: if inv.workspace_mode == "isolated_worktree" {
                3
            } else {
                2
            },
            tool_breakdown: if inv.workspace_mode == "isolated_worktree" {
                HashMap::from([
                    ("read".to_string(), 1),
                    ("edit".to_string(), 1),
                    ("bash".to_string(), 1),
                ])
            } else {
                HashMap::from([("read".to_string(), 1), ("search".to_string(), 1)])
            },
            cost_usd: Some(0.0),
        },
        cumulative_tokens: None,
        warnings: vec![],
        emitted_outputs,
    })
}

fn classify_structured_directives(text: &str) -> AdapterOutcome {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(q) = trimmed.strip_prefix("LATTICE_CLARIFY:") {
            return AdapterOutcome::ClarificationNeeded {
                question: q.trim().to_string(),
            };
        }
        if let Some(fb) = trimmed.strip_prefix("LATTICE_REJECT:") {
            return AdapterOutcome::Rejected {
                feedback: fb.trim().to_string(),
            };
        }
        if let Some(reason) = trimmed.strip_prefix("LATTICE_FAIL:") {
            return AdapterOutcome::Failed {
                reason: reason.trim().to_string(),
            };
        }
    }
    AdapterOutcome::Passed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_handoff_packet_tracks_fidelity_tiers() {
        let turns = vec![
            RecentTurn {
                seq: 1,
                role: "assistant".into(),
                event_kind: "assistant_message".into(),
                content_text: "First turn output.".into(),
            },
            RecentTurn {
                seq: 2,
                role: "assistant".into(),
                event_kind: "assistant_message".into(),
                content_text: "Second turn output.".into(),
            },
        ];

        let (f1, pkt1) = build_swap_handoff_packet(
            "run_1",
            "run_1:coder",
            "codex",
            "opencode",
            Some("tid_123".into()),
            "implement",
            "coder",
            "Build feature",
            "Tests pass",
            &turns,
            10,
            4096,
            vec![],
            vec![],
            None,
        );
        assert_eq!(f1, FidelityTier::ReconstructedHistory);
        assert_eq!(pkt1["omitted_turn_count"], 0);
        assert!(pkt1["native_session_id"].is_null());

        let (f2, pkt2) = build_swap_handoff_packet(
            "run_1",
            "run_1:coder",
            "codex",
            "opencode",
            None,
            "implement",
            "coder",
            "Build feature",
            "Tests pass",
            &turns,
            1,
            4096,
            vec![],
            vec![],
            None,
        );
        assert_eq!(f2, FidelityTier::SummaryOnly);
        assert_eq!(pkt2["omitted_turn_count"], 1);
    }

    #[test]
    fn interactive_pty_commands_support_all_installed_orchestrator_harnesses() {
        let cwd = Path::new("/tmp");
        for (provider, expected_flag) in [
            ("codex", "danger-full-access"),
            ("opencode", "--auto"),
            ("claude", "--dangerously-skip-permissions"),
            ("agy", "--prompt-interactive"),
            ("grok", "--always-approve"),
            ("cursor-agent", "--always-approve"),
            ("mock", "-c"),
        ] {
            let mut resolved = resolve_harness_profile(provider, &[], &[]);
            resolved.reasoning_effort = Some("high".to_string());
            let cmd = build_interactive_pty_command(
                &resolved,
                cwd,
                Some("hello orchestrator"),
                None,
                true,
                None,
            )
            .unwrap_or_else(|e| panic!("provider {provider} failed: {e}"));
            assert!(
                cmd.args.iter().any(|a| a == expected_flag),
                "provider {provider} args {:?} missing {expected_flag}",
                cmd.args
            );
            // Verify claude/agy use real --effort flag instead of invalid #effort model suffix
            if matches!(provider, "claude" | "agy") {
                assert!(cmd.args.windows(2).any(|w| w == ["--effort", "high"]));
            }
            if matches!(provider, "grok" | "cursor-agent") {
                assert!(cmd.args.windows(2).any(|w| w == ["--reasoning-effort", "high"]));
            }
        }

        let detected = discover_installed_harnesses();
        assert!(detected.iter().any(|d| d.provider == "mock" && d.installed));
        assert!(detected.iter().any(|d| d.provider == "agy"));
        assert!(detected.iter().any(|d| d.provider == "claude"));
        assert!(detected.iter().any(|d| d.provider == "grok"));
    }

    #[tokio::test]
    async fn c6_judge_headless_spec_prevents_flag_injection_enables_readonly_and_isolates_cwd() {
        let hostile_prompt = "--dangerously-skip-permissions -x eval_injection";

        // 1. Claude: passes prompt via stdin (never -p <prompt>), disables tools
        let claude = build_judge_headless_spec("claude", "claude-haiku-5-5", hostile_prompt);
        assert!(claude.pass_prompt_via_stdin);
        assert!(!claude.args.iter().any(|a| a.contains("dangerously-skip-permissions")));
        assert!(claude.args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(claude.args.windows(2).any(|w| w == ["--allowedTools", ""]));

        // 2. Codex: read-only sandbox + prompt via stdin (`-`)
        let codex = build_judge_headless_spec("codex", "gpt-6.1-sol", hostile_prompt);
        assert!(codex.pass_prompt_via_stdin);
        assert!(!codex.args.iter().any(|a| a.contains("dangerously-skip-permissions")));
        assert!(codex.args.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert_eq!(codex.args.last().map(String::as_str), Some("-"));

        // 3. OpenCode: prompt strictly after `--`
        let oc = build_judge_headless_spec("opencode", "auto", hostile_prompt);
        assert!(!oc.pass_prompt_via_stdin);
        let dd_idx = oc.args.iter().position(|a| a == "--").expect("missing --");
        assert_eq!(oc.args.get(dd_idx + 1).map(String::as_str), Some(hostile_prompt));

        // 4. Grok / Agy / Cursor-Agent: prompt via stdin (never `-p -flag` injection!)
        for h in ["grok", "agy", "cursor-agent"] {
            let sp = build_judge_headless_spec(h, "-malicious-model-flag", hostile_prompt);
            assert!(sp.pass_prompt_via_stdin, "{h} must pass prompt over stdin");
            assert!(!sp.args.iter().any(|a| a == hostile_prompt));
            assert!(!sp.args.iter().any(|a| a == "-malicious-model-flag"));
        }

        // 5. Isolated temp dir creates empty dir and cleans up on Drop
        let path_copy = {
            let iso = IsolatedJudgeTempDir::create().unwrap();
            assert!(iso.path().is_dir());
            assert_eq!(fs::read_dir(iso.path()).unwrap().count(), 0);
            iso.path().to_path_buf()
        };
        assert!(!path_copy.exists(), "isolated temp dir must be cleaned up on drop");

        // 6. read_pipe_capped enforces byte cap
        let big = vec![b'A'; 4096];
        let capped = read_pipe_capped(Some(std::io::Cursor::new(big)), 1024).await;
        assert_eq!(capped.len(), 1024);
    }
}
