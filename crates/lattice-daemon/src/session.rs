//! Durable workspace, tab, and pane layout.
//!
//! The file lives in the data directory, not the runtime directory, so stopping
//! `lattice daemon` and starting it again restores the same sessions. Each pane is
//! respawned in its saved working directory and its last screen is painted back
//! into the terminal emulator.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lattice_core::terminal::TerminalCell;
use lattice_pty::{AltScreenHistoryRing, HistoryFormat, PtyManager, PtySpawnSpec, ReadHistoryOpts};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CROCKFORD32: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
static ID_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDoc {
    pub version: u32,
    pub workspaces: Vec<Workspace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub panes: Vec<Pane>,
    pub focused: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pane {
    pub id: String,
    pub seat_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub cwd: String,
    pub program: String,
    pub args: Vec<String>,
    pub screen: Vec<String>,
}

impl SessionDoc {
    pub fn empty() -> Self {
        Self {
            version: 1,
            workspaces: Vec::new(),
            retired_ids: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct CachedSession {
    checked_at: std::time::Instant,
    mtime: Option<SystemTime>,
    len: u64,
    ino: u64,
    doc: std::sync::Arc<SessionDoc>,
    seat_names: std::sync::Arc<HashMap<String, String>>,
}

fn session_cache() -> &'static std::sync::RwLock<HashMap<PathBuf, CachedSession>> {
    static CACHE: OnceLock<std::sync::RwLock<HashMap<PathBuf, CachedSession>>> = OnceLock::new();
    CACHE.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

fn last_captured_output_ms() -> &'static Mutex<HashMap<(PathBuf, String), i64>> {
    static MAP: OnceLock<Mutex<HashMap<(PathBuf, String), i64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// Zero-clone cached loader returning `(Arc<SessionDoc>, Arc<seat_id -> display_name>)`.
fn load_cached_entry(data_dir: &Path) -> (std::sync::Arc<SessionDoc>, std::sync::Arc<HashMap<String, String>>) {
    let path = session_path(data_dir);
    // Lock-free RwLock read hit (150ms metadata TTL; `save_fast`/`save_internal` refresh immediately)
    if let Ok(guard) = session_cache().read()
        && let Some(cached) = guard.get(&path)
        && cached.checked_at.elapsed() < std::time::Duration::from_millis(150)
    {
        return (cached.doc.clone(), cached.seat_names.clone());
    }
    let Ok(meta) = fs::metadata(&path) else {
        if let Ok(mut guard) = session_cache().write() {
            guard.remove(&path);
        }
        return (
            std::sync::Arc::new(SessionDoc::empty()),
            std::sync::Arc::new(HashMap::new()),
        );
    };
    let mtime = meta.modified().ok();
    let len = meta.len();
    #[cfg(unix)]
    let ino = meta.ino();
    #[cfg(not(unix))]
    let ino = 0u64;
    if mtime.is_some()
        && let Ok(mut guard) = session_cache().write()
        && let Some(cached) = guard.get_mut(&path)
        && cached.mtime == mtime
        && cached.len == len
        && cached.ino == ino
    {
        cached.checked_at = std::time::Instant::now();
        return (cached.doc.clone(), cached.seat_names.clone());
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return (
            std::sync::Arc::new(SessionDoc::empty()),
            std::sync::Arc::new(HashMap::new()),
        );
    };
    let doc: SessionDoc = serde_json::from_str(&text).unwrap_or_else(|_| SessionDoc::empty());
    let names = std::sync::Arc::new(seat_display_names(&doc));
    let doc_arc = std::sync::Arc::new(doc);
    if let Ok(mut guard) = session_cache().write() {
        guard.insert(
            path,
            CachedSession {
                checked_at: std::time::Instant::now(),
                mtime,
                len,
                ino,
                doc: doc_arc.clone(),
                seat_names: names.clone(),
            },
        );
    }
    (doc_arc, names)
}

pub fn load_arc(data_dir: &Path) -> std::sync::Arc<SessionDoc> {
    load_cached_entry(data_dir).0
}

pub fn seat_display_names_cached(data_dir: &Path) -> std::sync::Arc<HashMap<String, String>> {
    load_cached_entry(data_dir).1
}

/// Fresh disk-validated loader (bypasses the 150ms read TTL) for use inside `session_write_lock()`
/// so Rust mutators NEVER clobber concurrent writes from `web/control-bus.mjs` or another process.
fn load_fresh(data_dir: &Path) -> SessionDoc {
    let path = session_path(data_dir);
    let Ok(meta) = fs::metadata(&path) else {
        if let Ok(mut guard) = session_cache().write() {
            guard.remove(&path);
        }
        return SessionDoc::empty();
    };
    let mtime = meta.modified().ok();
    let len = meta.len();
    #[cfg(unix)]
    let ino = meta.ino();
    #[cfg(not(unix))]
    let ino = 0u64;
    if mtime.is_some()
        && let Ok(guard) = session_cache().read()
        && let Some(cached) = guard.get(&path)
        && cached.mtime == mtime
        && cached.len == len
        && cached.ino == ino
    {
        return (*cached.doc).clone();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return SessionDoc::empty();
    };
    let doc: SessionDoc = serde_json::from_str(&text).unwrap_or_else(|_| SessionDoc::empty());
    let names = std::sync::Arc::new(seat_display_names(&doc));
    let doc_arc = std::sync::Arc::new(doc.clone());
    if let Ok(mut guard) = session_cache().write() {
        guard.insert(
            path,
            CachedSession {
                checked_at: std::time::Instant::now(),
                mtime,
                len,
                ino,
                doc: doc_arc,
                seat_names: names,
            },
        );
    }
    doc
}

pub fn load(data_dir: &Path) -> SessionDoc {
    (*load_arc(data_dir)).clone()
}

fn save_disk_only(data_dir: &Path, doc: &SessionDoc, sync_disk: bool) {
    let _ = fs::create_dir_all(data_dir);
    let path = session_path(data_dir);
    let text = if sync_disk {
        serde_json::to_string_pretty(doc).unwrap_or_else(|_| "{}".into())
    } else {
        serde_json::to_string(doc).unwrap_or_else(|_| "{}".into())
    };
    let tmp = data_dir.join(format!(".session.json.tmp.{}", uuid::Uuid::new_v4().simple()));
    if let Ok(mut file) = lattice_core::platform::open_private_new(&tmp) {
        let _ = file.write_all(text.as_bytes());
        if sync_disk {
            let _ = file.sync_all();
        }
        drop(file);
        #[cfg(windows)]
        let _ = fs::remove_file(&path);
        let _ = fs::rename(&tmp, &path);
        let _ = lattice_core::platform::set_private_file_perms(&path);
    }
}

fn save_internal(data_dir: &Path, doc: &SessionDoc, sync_disk: bool) {
    let path = session_path(data_dir);
    save_disk_only(data_dir, doc, sync_disk);
    let meta = fs::metadata(&path).ok();
    #[cfg(unix)]
    let ino = meta.as_ref().map(|m| m.ino()).unwrap_or(0);
    #[cfg(not(unix))]
    let ino = 0u64;
    let names = std::sync::Arc::new(seat_display_names(doc));
    if let Ok(mut guard) = session_cache().write() {
        guard.insert(
            path,
            CachedSession {
                checked_at: std::time::Instant::now(),
                mtime: meta.as_ref().and_then(|m| m.modified().ok()),
                len: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                ino,
                doc: std::sync::Arc::new(doc.clone()),
                seat_names: names,
            },
        );
    }
}

pub fn save(data_dir: &Path, doc: &SessionDoc) {
    save_internal(data_dir, doc, true);
}

/// Fast atomic cache + non-fsync atomic temp-file rename so `session.json` survives instant
/// `SIGKILL` (`kill -9`) immediately after `open_pane` while staying `<0.5ms`!
pub fn save_fast(data_dir: &Path, doc: &SessionDoc) {
    save_internal(data_dir, doc, false);
}

fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn random_token3() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = ID_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let h = mix64(nanos ^ seq.rotate_left(17) ^ pid.rotate_left(33));
    let c0 = CROCKFORD32[(h & 0x1f) as usize] as char;
    let c1 = CROCKFORD32[((h >> 5) & 0x1f) as usize] as char;
    let c2 = CROCKFORD32[((h >> 10) & 0x1f) as usize] as char;
    format!("{c0}{c1}{c2}")
}

/// Generate a short, immutable, Crockford-Base32 instance ID (`w<3>`, `t<3>`, `p<3>`, etc.)
/// locked to that instantiation forever — never shifting on move/reorder and never reusing
/// retired IDs from closed workspaces, tabs, or panes.
pub fn next_unique_id(prefix: &str, existing: &[String], retired: &[String]) -> String {
    for _ in 0..256 {
        let candidate = format!("{prefix}{}", random_token3());
        if !existing.iter().any(|have| have.eq_ignore_ascii_case(&candidate))
            && !retired.iter().any(|old| old.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    // High-capacity 4-char fallback if 3-char space is saturated
    loop {
        let candidate = format!("{prefix}{}{}", random_token3(), CROCKFORD32[(ID_NONCE.fetch_add(1, Ordering::Relaxed) & 0x1f) as usize] as char);
        if !existing.iter().any(|have| have.eq_ignore_ascii_case(&candidate))
            && !retired.iter().any(|old| old.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
}

fn retire_id(doc: &mut SessionDoc, id: &str) {
    if id.is_empty() || doc.retired_ids.iter().any(|x| x == id) {
        return;
    }
    doc.retired_ids.push(id.to_string());
    if doc.retired_ids.len() > 1024 {
        let excess = doc.retired_ids.len() - 1024;
        doc.retired_ids.drain(0..excess);
    }
}

pub fn ensure_default(data_dir: &Path, cwd: &Path) -> SessionDoc {
    let mut doc = load(data_dir);
    if doc.workspaces.is_empty() {
        let cwd = cwd.display().to_string();
        let ws_name = Path::new(&cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("machine")
            .to_string();
        let ws_id = next_unique_id("w", &[], &doc.retired_ids);
        let tab_id = next_unique_id("t", &[], &doc.retired_ids);
        let pane_id = next_unique_id("p", &[], &doc.retired_ids);
        let seat_id = format!("pane-{}", pane_id.trim_start_matches('p'));
        doc.workspaces.push(Workspace {
            id: ws_id,
            name: ws_name,
            cwd: cwd.clone(),
            active_tab: 0,
            tabs: vec![Tab {
                id: tab_id,
                name: "1".into(),
                focused: 0,
                panes: vec![Pane {
                    id: pane_id,
                    seat_id,
                    name: String::new(),
                    cwd,
                    program: default_shell_program(),
                    args: Vec::new(),
                    screen: Vec::new(),
                }],
            }],
        });
        save(data_dir, &doc);
    }
    doc
}

fn sanitize_seat_filename(seat_id: &str) -> String {
    let cleaned: String = seat_id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if cleaned.is_empty() {
        "seat".to_string()
    } else {
        cleaned
    }
}

#[cfg(unix)]
fn build_augmented_unix_path(cur_path: &str, home: Option<&str>, is_macos: bool) -> String {
    let mut parts: Vec<String> = cur_path
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut push_unique = |dir: String, front: bool| {
        if !dir.is_empty() && !parts.iter().any(|p| p == &dir) {
            if front {
                parts.insert(0, dir);
            } else {
                parts.push(dir);
            }
        }
    };
    if let Some(h) = home.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(format!("{h}/.local/bin"), true);
        // Append existing user toolchain bin/shim directories so harnesses installed via
        // npm, nvm, fnm, volta, bun, cargo, mise, or asdf resolve even from launchd/systemd.
        let mut user_dirs: Vec<String> = vec![
            format!("{h}/.npm-global/bin"),
            format!("{h}/.volta/bin"),
            format!("{h}/.bun/bin"),
            format!("{h}/.cargo/bin"),
            format!("{h}/.opencode/bin"),
            format!("{h}/.grok/bin"),
            format!("{h}/.local/share/mise/shims"),
            format!("{h}/.asdf/shims"),
        ];
        if is_macos {
            user_dirs.push(format!("{h}/Library/Application Support/fnm/aliases/default/bin"));
        }
        user_dirs.push(format!("{h}/.local/share/fnm/aliases/default/bin"));
        for d in user_dirs {
            if Path::new(&d).is_dir() {
                push_unique(d, false);
            }
        }
        // If nvm is installed, include the newest installed Node version's bin directory.
        let nvm_versions = Path::new(h).join(".nvm").join("versions").join("node");
        if let Ok(rd) = fs::read_dir(&nvm_versions) {
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            if let Some(latest) = dirs.pop() {
                push_unique(latest.display().to_string(), false);
            }
        }
    }
    if is_macos {
        push_unique("/opt/homebrew/bin".to_string(), false);
        push_unique("/opt/homebrew/sbin".to_string(), false);
    }
    push_unique("/usr/local/bin".to_string(), false);
    parts.join(":")
}

fn pane_spawn_env(runtime_dir: &Path, pane: &Pane) -> HashMap<String, String> {
    let bus_sock = runtime_dir.join("bus.sock");
    let ctrl_sock = runtime_dir.join("control.sock");
    let seq_file = runtime_dir
        .join("inbox-seq")
        .join(format!("{}.seq", sanitize_seat_filename(&pane.seat_id)));
    let mut env = HashMap::new();
    env.insert("LATTICE_ENV".to_string(), "1".to_string());
    env.insert("LATTICE_SEAT_ID".to_string(), pane.seat_id.clone());
    env.insert("LATTICE_PANE_ID".to_string(), pane.id.clone());
    if !pane.name.trim().is_empty() {
        env.insert("LATTICE_PANE_NAME".to_string(), pane.name.trim().to_string());
    }
    env.insert(
        "LATTICE_RUNTIME_DIR".to_string(),
        runtime_dir.display().to_string(),
    );
    env.insert(
        "LATTICE_BUS_SOCKET".to_string(),
        bus_sock.display().to_string(),
    );
    env.insert(
        "LATTICE_SOCKET_PATH".to_string(),
        ctrl_sock.display().to_string(),
    );
    env.insert(
        "LATTICE_INBOX_SEQ_FILE".to_string(),
        seq_file.display().to_string(),
    );
    // Ensure user toolchain directories (`~/.local/bin`, Homebrew on macOS, npm/nvm/fnm/volta/bun/cargo/mise/asdf)
    // are on PATH so harnesses like `codex`, `claude`, and `opencode` resolve even when the daemon
    // was launched from a minimal systemd/launchd/non-login SSH environment.
    #[cfg(unix)]
    {
        if std::env::var("SHELL")
            .ok()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            env.insert("SHELL".to_string(), lattice_core::default_shell_path());
        }
        let cur_path = std::env::var("PATH").unwrap_or_default();
        let home_opt = std::env::var("HOME").ok();
        let augmented = build_augmented_unix_path(&cur_path, home_opt.as_deref(), cfg!(target_os = "macos"));
        env.insert("PATH".to_string(), augmented);
    }
    if let Ok(raw_mcp) = fs::read_to_string(runtime_dir.join("mcp.json"))
        && let Ok(v) = serde_json::from_str::<Value>(&raw_mcp)
        && let Some(url) = v["url"].as_str().map(str::trim).filter(|s| !s.is_empty())
    {
        let sep = if url.contains('?') { '&' } else { '?' };
        env.insert(
            "LATTICE_MCP_URL".to_string(),
            format!("{url}{sep}mode=orchestrator&seat={}", pane.seat_id),
        );
    }
    env
}

fn lattice_exe_path() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(String::from))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "lattice".to_string())
}

fn harness_basename(program: &str) -> String {
    Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .trim()
        .to_ascii_lowercase()
}

/// Automatically wires native per-seat MCP (`team`) + fast zero-PTY inbox hooks into supported
/// coding harnesses spawned inside Lattice panes so agents discover teammates & messaging natively
/// on Turn 0 without prompt hints or terminal keystroke injection.
fn auto_wire_harness_spawn(
    runtime_dir: &Path,
    pane: &Pane,
    program: &str,
    base_args: &[String],
    env: &mut HashMap<String, String>,
) -> Vec<String> {
    let mut args = base_args.to_vec();
    if std::env::var("LATTICE_NO_AUTO_MCP")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return args;
    }
    let kind = harness_basename(program);
    if !matches!(
        kind.as_str(),
        "claude" | "codex" | "opencode" | "grok" | "agy" | "cursor-agent"
    ) {
        return args;
    }

    let lattice_bin = lattice_exe_path();
    let safe_seat = sanitize_seat_filename(&pane.seat_id);
    let mcp_dir = runtime_dir.join("seat-mcp");
    let _ = lattice_core::platform::ensure_private_dir(&mcp_dir);
    let mcp_cfg_path = mcp_dir.join(format!("{safe_seat}.json"));

    // Prefer the always-on in-daemon Streamable-HTTP MCP server when `<runtime_dir>/mcp.json`
    // is present (0 child process spawn, 0 UDS hops, direct in-process SeatMailboxHub dispatch!).
    let always_on_http: Option<(String, String)> = fs::read_to_string(runtime_dir.join("mcp.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            let url = v["url"].as_str()?.trim().to_string();
            let tok = v["token"].as_str()?.trim().to_string();
            (!url.is_empty() && !tok.is_empty()).then_some((url, tok))
        });

    let mcp_json = if let Some((ref url, ref tok)) = always_on_http {
        json!({
            "mcpServers": {
                "team": {
                    "type": "http",
                    "url": format!("{url}?seat={}", pane.seat_id),
                    "headers": {
                        "Authorization": format!("Bearer {tok}"),
                        "X-Lattice-Seat": pane.seat_id
                    }
                }
            }
        })
    } else {
        json!({
            "mcpServers": {
                "team": {
                    "command": lattice_bin,
                    "args": ["mcp", "--mode", "team", "--seat", pane.seat_id],
                    "env": {
                        "LATTICE_RUNTIME_DIR": runtime_dir.display().to_string(),
                        "LATTICE_SEAT_ID": pane.seat_id,
                        "LATTICE_SOCKET_PATH": runtime_dir.join("control.sock").display().to_string(),
                    }
                }
            }
        })
    };
    let mcp_written = serde_json::to_vec_pretty(&mcp_json)
        .ok()
        .and_then(|bytes| lattice_core::platform::write_private_atomic(&mcp_cfg_path, &bytes).ok())
        .is_some();

    match kind.as_str() {
        "claude" => {
            if mcp_written && !args.iter().any(|a| a == "--mcp-config") {
                args.push("--mcp-config".to_string());
                args.push(mcp_cfg_path.display().to_string());
            }
            if !args.iter().any(|a| a == "--settings") {
                let hook_dir = runtime_dir.join("seat-hooks");
                let _ = lattice_core::platform::ensure_private_dir(&hook_dir);
                let hook_cfg_path = hook_dir.join(format!("{safe_seat}.json"));
                let quoted_bin = format!("'{}'", lattice_bin.replace('\'', "'\\''"));
                let quoted_seat = format!("'{}'", pane.seat_id.replace('\'', "'\\''"));
                let hooks_json = json!({
                    "hooks": {
                        "PostToolUse": [{
                            "matcher": "*",
                            "hooks": [{
                                "type": "command",
                                "command": format!("{quoted_bin} hook inbox --seat {quoted_seat} --event PostToolUse"),
                                "timeout": 5
                            }]
                        }],
                        "UserPromptSubmit": [{
                            "hooks": [{
                                "type": "command",
                                "command": format!("{quoted_bin} hook inbox --seat {quoted_seat} --event UserPromptSubmit"),
                                "timeout": 5
                            }]
                        }],
                        "Stop": [{
                            "hooks": [{
                                "type": "command",
                                "command": format!("{quoted_bin} hook inbox --seat {quoted_seat} --event Stop"),
                                "timeout": 5
                            }]
                        }]
                    }
                });
                if let Ok(bytes) = serde_json::to_vec_pretty(&hooks_json)
                    && lattice_core::platform::write_private_atomic(&hook_cfg_path, &bytes).is_ok()
                {
                    args.push("--settings".to_string());
                    args.push(hook_cfg_path.display().to_string());
                }
            }
        }
        "codex" => {
            let has_team_mcp = args.iter().any(|a| a.contains("mcp_servers.team."));
            // Never inject stdio `command`/`args` on top of an HTTP `mcp_servers.team` with `url`
            // (Codex v0.180+ aborts with "Error: url is not supported for stdio in `mcp_servers.team`").
            let user_team_has_url = std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".codex/config.toml"))
                .and_then(|p| fs::read_to_string(p).ok())
                .is_some_and(|raw| {
                    let mut in_team = false;
                    for line in raw.lines() {
                        let t = line.trim();
                        if t.starts_with('[') && t.ends_with(']') {
                            in_team = t == "[mcp_servers.team]";
                            continue;
                        }
                        if in_team && t.starts_with("url") && t.contains('=') {
                            return true;
                        }
                    }
                    false
                });
            if !has_team_mcp && !user_team_has_url {
                let esc = |s: &str| {
                    let mut out = String::with_capacity(s.len() + 2);
                    out.push('"');
                    for ch in s.chars() {
                        match ch {
                            '\\' => out.push_str("\\\\"),
                            '"' => out.push_str("\\\""),
                            _ => out.push(ch),
                        }
                    }
                    out.push('"');
                    out
                };
                args.push("-c".to_string());
                args.push(format!("mcp_servers.team.command={}", esc(&lattice_bin)));
                args.push("-c".to_string());
                args.push(format!(
                    "mcp_servers.team.args=[\"mcp\",\"--mode\",\"team\",\"--seat\",{}]",
                    esc(&pane.seat_id)
                ));
            }
        }
        "opencode" => {
            // Isolate every launched OpenCode pane onto its own private ephemeral server/port
            // so closing a pane cleanly terminates that instance and never leaks tabs into a
            // shared `opencode serve --service` background server.
            let has_server_mode = args.iter().any(|a| {
                a == "--standalone" || a == "--server" || a.starts_with("--server=")
            });
            if !has_server_mode {
                args.insert(0, "--standalone".to_string());
            }
            if !env.contains_key("OPENCODE_CONFIG_CONTENT")
                && std::env::var_os("OPENCODE_CONFIG_CONTENT").is_none()
            {
                let oc_cfg = if let Some((ref url, ref tok)) = always_on_http {
                    let sep = if url.contains('?') { '&' } else { '?' };
                    json!({
                        "mcp": {
                            "team": {
                                "type": "remote",
                                "url": format!("{url}{sep}mode=orchestrator&seat={}", pane.seat_id),
                                "headers": {
                                    "Authorization": format!("Bearer {tok}"),
                                    "X-Lattice-Seat": pane.seat_id
                                },
                                "enabled": true
                            }
                        }
                    })
                } else {
                    json!({
                        "mcp": {
                            "team": {
                                "type": "local",
                                "command": [lattice_bin, "mcp", "--mode", "team", "--seat", pane.seat_id],
                                "enabled": true
                            }
                        }
                    })
                };
                if let Ok(s) = serde_json::to_string(&oc_cfg) {
                    env.insert("OPENCODE_CONFIG_CONTENT".to_string(), s);
                }
            }
        }
        _ => {}
    }

    args
}

pub fn restore(data_dir: &Path, runtime_dir: &Path, pty: &PtyManager, cwd: &Path) {
    let doc = ensure_default(data_dir, cwd);
    for workspace in &doc.workspaces {
        for tab in &workspace.tabs {
            for pane in &tab.panes {
                // Skip panes already adopted live across an in-place daemon hot-reload!
                if pty.is_alive(&pane.seat_id) {
                    continue;
                }
                let cwd = if pane.cwd.is_empty() {
                    workspace.cwd.clone()
                } else {
                    pane.cwd.clone()
                };
                let spec = PtySpawnSpec {
                    seat_id: pane.seat_id.clone(),
                    program: pane.program.clone(),
                    args: pane.args.clone(),
                    cwd: PathBuf::from(&cwd),
                    cols: 100,
                    rows: 30,
                    env: pane_spawn_env(runtime_dir, pane),
                    env_remove: Vec::new(),
                    sandbox: None,
                };
                if pty.spawn(spec).is_ok() && !pane.screen.is_empty() {
                    pty.replay_history(&pane.seat_id, &pane.screen.join("\n"));
                }
            }
        }
    }
}

fn session_write_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub fn open_workspace(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    name: &str,
    cwd: &str,
) -> Value {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let ids: Vec<String> = doc.workspaces.iter().map(|w| w.id.clone()).collect();
    let id = next_unique_id("w", &ids, &doc.retired_ids);
    let cwd = if cwd.is_empty() {
        default_cwd()
    } else {
        cwd.to_string()
    };
    let tab = new_tab(&doc, &cwd);
    let workspace = Workspace {
        id: id.clone(),
        name: if name.is_empty() { id.clone() } else { name.to_string() },
        cwd,
        active_tab: 0,
        tabs: vec![tab],
    };
    let tab_id = workspace.tabs.first().map(|t| t.id.clone());
    let first_pane = workspace.tabs.first().and_then(|t| t.panes.first());
    let pane_id = first_pane.map(|p| p.id.clone());
    let seat_id = first_pane.map(|p| p.seat_id.clone());
    let pid = spawn_new_panes(pty, runtime_dir, &workspace.tabs);
    doc.workspaces.push(workspace);
    save(data_dir, &doc);
    json!({
        "workspace_id": id,
        "tab_id": tab_id,
        "pane_id": pane_id,
        "seat_id": seat_id,
        "pid": pid,
    })
}

#[allow(dead_code)]
pub fn open_tab(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    name: &str,
    program: &str,
) -> Result<Value, String> {
    open_tab_with_options(data_dir, runtime_dir, pty, workspace_id, name, "", program, None)
}

#[allow(clippy::too_many_arguments)]
pub fn open_tab_with_options(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    name: &str,
    cwd_override: &str,
    program: &str,
    extra_args: Option<Vec<String>>,
) -> Result<Value, String> {
    open_tab_with_size(
        data_dir,
        runtime_dir,
        pty,
        workspace_id,
        name,
        cwd_override,
        program,
        extra_args,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn open_tab_with_size(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    name: &str,
    cwd_override: &str,
    program: &str,
    extra_args: Option<Vec<String>>,
    initial_size: Option<(u16, u16)>,
) -> Result<Value, String> {
    let (tab_id, panes, pane_id, seat_id) = {
        let _write_guard = session_write_lock();
        let mut doc = load_fresh(data_dir);
        let tab_ids = all_tab_ids(&doc);
        let pane_ids = all_pane_ids(&doc);
        let seat_ids = all_seat_ids(&doc);
        let retired = doc.retired_ids.clone();
        let workspace = doc
            .workspaces
            .iter_mut()
            .find(|w| workspace_id.is_empty() || w.id.eq_ignore_ascii_case(workspace_id))
            .ok_or_else(|| "no workspace".to_string())?;
        let cwd = if cwd_override.trim().is_empty() {
            workspace.cwd.clone()
        } else {
            cwd_override.trim().to_string()
        };
        let default_tab_name = (workspace.tabs.len() + 1).to_string();
        let mut pane = pane_from(&pane_ids, &seat_ids, &retired, &cwd, program);
        if !name.trim().is_empty() {
            pane.name = name.trim().to_string();
        }
        let fell_back_to_shell = !program.trim().is_empty()
            && program.trim() != "default"
            && pane.program == default_shell_program()
            && !program.trim().ends_with(&pane.program);
        if let Some(args) = extra_args
            && !fell_back_to_shell
        {
            pane.args = args;
        }
        let mut tab = Tab {
            id: next_unique_id("t", &tab_ids, &retired),
            name: if name.is_empty() {
                default_tab_name
            } else {
                name.to_string()
            },
            focused: 0,
            panes: vec![pane],
        };
        if !name.is_empty() {
            tab.name = name.to_string();
        }
        let tab_id = tab.id.clone();
        let panes = tab.panes.clone();
        let pane_id = panes.first().map(|p| p.id.clone());
        let seat_id = panes.first().map(|p| p.seat_id.clone());
        workspace.tabs.push(tab);
        workspace.active_tab = workspace.tabs.len() - 1;
        save_fast(data_dir, &doc);
        (tab_id, panes, pane_id, seat_id)
    };
    let pid = spawn_panes_with_size(pty, runtime_dir, &panes, initial_size);
    Ok(json!({
        "tab_id": tab_id,
        "pane_id": pane_id,
        "seat_id": seat_id,
        "pid": pid,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn open_pane_with_options(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    tab_id: &str,
    cwd: &str,
    program: &str,
    name: Option<&str>,
    extra_args: Option<Vec<String>>,
) -> Result<Value, String> {
    open_pane_with_size(
        data_dir,
        runtime_dir,
        pty,
        workspace_id,
        tab_id,
        cwd,
        program,
        name,
        extra_args,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn open_pane_with_size(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    tab_id: &str,
    cwd: &str,
    program: &str,
    name: Option<&str>,
    extra_args: Option<Vec<String>>,
    initial_size: Option<(u16, u16)>,
) -> Result<Value, String> {
    let (pane_to_spawn, seat_id, pane_id, pane_name) = {
        let _write_guard = session_write_lock();
        let mut doc = load_fresh(data_dir);
        let pane_ids = all_pane_ids(&doc);
        let seat_ids = all_seat_ids(&doc);
        let retired = doc.retired_ids.clone();
        let workspace = doc
            .workspaces
            .iter_mut()
            .find(|w| workspace_id.is_empty() || w.id.eq_ignore_ascii_case(workspace_id))
            .ok_or_else(|| "no workspace".to_string())?;
        let fallback = workspace.cwd.clone();
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|t| tab_id.is_empty() || t.id.eq_ignore_ascii_case(tab_id))
            .ok_or_else(|| "no tab".to_string())?;
        let mut pane = pane_from(
            &pane_ids,
            &seat_ids,
            &retired,
            if cwd.is_empty() { &fallback } else { cwd },
            program,
        );
        if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
            pane.name = n.to_string();
        }
        // Only attach extra_args when the requested program was accepted (never pass harness flags
        // like `--auto` to a fallback shell if `plain_program` rejected an invalid program string).
        let fell_back_to_shell = !program.trim().is_empty()
            && program.trim() != "default"
            && pane.program == default_shell_program()
            && !program.trim().ends_with(&pane.program);
        if let Some(args) = extra_args
            && !fell_back_to_shell
        {
            pane.args = args;
        }
        let seat_id = pane.seat_id.clone();
        let pane_id = pane.id.clone();
        let pane_name = pane.name.clone();
        let pane_to_spawn = pane.clone();
        tab.panes.push(pane);
        tab.focused = tab.panes.len() - 1;
        save_fast(data_dir, &doc);
        (pane_to_spawn, seat_id, pane_id, pane_name)
    };
    let pid = spawn_panes_with_size(pty, runtime_dir, &[pane_to_spawn], initial_size);
    Ok(json!({"pane_id": pane_id, "seat_id": seat_id, "name": pane_name, "pid": pid}))
}

pub fn set_pane_name(data_dir: &Path, target: &str, name: &str) -> Result<Value, String> {
    let clean = name.trim();
    if clean.is_empty() || clean.len() > 80 {
        return Err("pane name must be 1..=80 characters".to_string());
    }
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    for ws in &mut doc.workspaces {
        for tab in &mut ws.tabs {
            for pane in &mut tab.panes {
                if pane.seat_id == resolved.seat_id {
                    pane.name = clean.to_string();
                    save(data_dir, &doc);
                    return Ok(json!({
                        "ok": true,
                        "seat_id": resolved.seat_id,
                        "target": resolved.target,
                        "name": clean,
                    }));
                }
            }
        }
    }
    Err(format!("pane target '{target}' not found"))
}

#[allow(dead_code)]
pub fn open_pane(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    tab_id: &str,
    cwd: &str,
    program: &str,
) -> Result<Value, String> {
    open_pane_with_options(data_dir, runtime_dir, pty, workspace_id, tab_id, cwd, program, None, None)
}

/// Respawns a dead/exited pane's PTY in-place while preserving its immutable `pane_id` and `seat_id`.
pub fn respawn_pane(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    target: &str,
) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let pane = doc
        .workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .flat_map(|t| t.panes.iter())
        .find(|p| p.seat_id == resolved.seat_id)
        .cloned()
        .ok_or_else(|| format!("pane seat '{}' not found", resolved.seat_id))?;
    let cwd = if pane.cwd.is_empty() {
        default_cwd()
    } else {
        pane.cwd.clone()
    };
    let mut program = plain_program(&pane.program);
    let mut env = pane_spawn_env(runtime_dir, &pane);
    let base_args = default_shell_args(&program, &pane.args, cfg!(target_os = "macos"));
    let args = auto_wire_harness_spawn(runtime_dir, &pane, &program, &base_args, &mut env);
    let spec = PtySpawnSpec {
        seat_id: pane.seat_id.clone(),
        program: program.clone(),
        args,
        cwd: PathBuf::from(&cwd),
        cols: 100,
        rows: 30,
        env: env.clone(),
        env_remove: Vec::new(),
        sandbox: None,
    };
    let mut fallback_shell = false;
    let pid = match pty.spawn(spec) {
        Ok(pid) => pid,
        Err(orig_err) => {
            let sh = default_shell_program();
            if program != sh {
                let fb_args = default_shell_args(&sh, &[], cfg!(target_os = "macos"));
                let fb_spec = PtySpawnSpec {
                    seat_id: pane.seat_id.clone(),
                    program: sh.clone(),
                    args: fb_args,
                    cwd: PathBuf::from(&cwd),
                    cols: 100,
                    rows: 30,
                    env,
                    env_remove: Vec::new(),
                    sandbox: None,
                };
                match pty.spawn(fb_spec) {
                    Ok(pid) => {
                        program = sh;
                        fallback_shell = true;
                        pid
                    }
                    Err(_) => return Err(orig_err.to_string()),
                }
            } else {
                return Err(orig_err.to_string());
            }
        }
    };
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "pane_id": pane.id,
        "seat_id": pane.seat_id,
        "program": program,
        "cwd": cwd,
        "pid": pid,
        "fallback_shell": fallback_shell,
    }))
}

pub fn capture(data_dir: &Path, pty: &PtyManager) {
    // Phase 1 (lock-free): Snapshot dirty PTY screens without holding `session_write_lock()`.
    let doc_snap = load_arc(data_dir);
    let dir_key = data_dir.to_path_buf();
    let prev_map: HashMap<String, i64> = last_captured_output_ms()
        .lock()
        .map(|guard| {
            guard
                .iter()
                .filter(|((d, _), _)| d == &dir_key)
                .map(|((_, seat), &ts)| (seat.clone(), ts))
                .collect()
        })
        .unwrap_or_default();

    let mut active_seats: HashSet<String> = HashSet::new();
    let mut updated_output_ms: Vec<(String, i64)> = Vec::new();
    let mut screen_updates: HashMap<String, Vec<String>> = HashMap::new();
    for workspace in &doc_snap.workspaces {
        for tab in &workspace.tabs {
            for pane in &tab.panes {
                active_seats.insert(pane.seat_id.clone());
                let Some(cur_output_ms) = pty.last_output_epoch_ms(&pane.seat_id) else {
                    continue;
                };
                if prev_map.get(&pane.seat_id).copied() == Some(cur_output_ms) {
                    continue;
                }
                let Ok((snap, _)) = pty.snapshot(&pane.seat_id) else {
                    continue;
                };
                updated_output_ms.push((pane.seat_id.clone(), cur_output_ms));
                let mut screen: Vec<String> = snap
                    .grid
                    .iter()
                    .map(|row| row_text(row))
                    .collect();
                while screen.last().is_some_and(|line| line.trim().is_empty()) {
                    screen.pop();
                }
                if screen != pane.screen {
                    screen_updates.insert(pane.seat_id.clone(), screen);
                }
            }
        }
    }
    if let Ok(mut guard) = last_captured_output_ms().lock() {
        for (seat_id, ts) in updated_output_ms {
            guard.insert((dir_key.clone(), seat_id), ts);
        }
        guard.retain(|(d, seat), _| d != &dir_key || active_seats.contains(seat));
    }
    if screen_updates.is_empty() {
        return;
    }

    // Phase 2 (serialized under `session_write_lock()`): Re-load the freshest `SessionDoc` and
    // merge ONLY `pane.screen` for seats that still exist so concurrent workspace/tab/pane opens
    // or closes can NEVER be clobbered by a stale screen-capture snapshot!
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let mut changed = false;
    for workspace in &mut doc.workspaces {
        for tab in &mut workspace.tabs {
            for pane in &mut tab.panes {
                if let Some(screen) = screen_updates.remove(&pane.seat_id)
                    && pane.screen != screen
                {
                    pane.screen = screen;
                    changed = true;
                }
            }
        }
    }
    if changed {
        save_internal(data_dir, &doc, false);
    }
}

fn row_text(cells: &[TerminalCell]) -> String {
    let mut line = String::new();
    for cell in cells {
        line.push_str(&cell.text);
    }
    line.trim_end().to_string()
}

fn default_cwd() -> String {
    lattice_core::platform::home_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| if cfg!(windows) { "C:\\".into() } else { "/".into() })
}

fn default_shell_program() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC")
            .ok()
            .and_then(|s| {
                Path::new(&s)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
            .unwrap_or_else(|| "powershell.exe".into())
    }
    #[cfg(not(windows))]
    {
        let shell_path = lattice_core::default_shell_path();
        Path::new(&shell_path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
            .unwrap_or_else(|| if cfg!(target_os = "macos") { "zsh".into() } else { "sh".into() })
    }
}

fn new_tab(doc: &SessionDoc, cwd: &str) -> Tab {
    let tab_ids = all_tab_ids(doc);
    let pane_ids = all_pane_ids(doc);
    let seat_ids = all_seat_ids(doc);
    Tab {
        id: next_unique_id("t", &tab_ids, &doc.retired_ids),
        name: "1".into(),
        focused: 0,
        panes: vec![pane_from(&pane_ids, &seat_ids, &doc.retired_ids, cwd, "")],
    }
}

fn plain_program(program: &str) -> String {
    let trimmed = program.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return default_shell_program();
    }
    let ok_bare = trimmed.len() <= 64
        && !trimmed.starts_with('-')
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok_bare {
        return trimmed.to_string();
    }
    // Also accept safe absolute executable paths (e.g. `/home/agent/.local/bin/opencode`, `/bin/sh`)
    // with no `..` traversal or shell metacharacters.
    let ok_abs = trimmed.starts_with('/')
        && trimmed.len() <= 256
        && !trimmed.contains("..")
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
        && Path::new(trimmed)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|base| !base.is_empty() && !base.starts_with('-'));
    if ok_abs {
        return trimmed.to_string();
    }
    default_shell_program()
}

fn pane_from(
    pane_ids: &[String],
    seat_ids: &[String],
    retired: &[String],
    cwd: &str,
    program: &str,
) -> Pane {
    let pane_id = next_unique_id("p", pane_ids, retired);
    let suffix = pane_id.trim_start_matches('p');
    let candidate_seat = format!("pane-{suffix}");
    let seat_id = if seat_ids.iter().any(|s| s.eq_ignore_ascii_case(&candidate_seat))
        || retired.iter().any(|s| s.eq_ignore_ascii_case(&candidate_seat))
    {
        next_unique_id("pane-", seat_ids, retired)
    } else {
        candidate_seat
    };
    Pane {
        id: pane_id,
        seat_id,
        name: String::new(),
        cwd: cwd.to_string(),
        program: plain_program(program),
        args: Vec::new(),
        screen: Vec::new(),
    }
}

fn all_tab_ids(doc: &SessionDoc) -> Vec<String> {
    doc.workspaces.iter().flat_map(|w| w.tabs.iter().map(|t| t.id.clone())).collect()
}

fn all_pane_ids(doc: &SessionDoc) -> Vec<String> {
    doc.workspaces
        .iter()
        .flat_map(|w| w.tabs.iter().flat_map(|t| t.panes.iter().map(|p| p.id.clone())))
        .collect()
}

fn all_seat_ids(doc: &SessionDoc) -> Vec<String> {
    doc.workspaces
        .iter()
        .flat_map(|w| w.tabs.iter().flat_map(|t| t.panes.iter().map(|p| p.seat_id.clone())))
        .collect()
}

fn spawn_new_panes(pty: &PtyManager, runtime_dir: &Path, tabs: &[Tab]) -> Option<u32> {
    let mut first_pid = None;
    for tab in tabs {
        let pid = spawn_panes(pty, runtime_dir, &tab.panes);
        if first_pid.is_none() {
            first_pid = pid;
        }
    }
    first_pid
}

fn spawn_panes(pty: &PtyManager, runtime_dir: &Path, panes: &[Pane]) -> Option<u32> {
    spawn_panes_with_size(pty, runtime_dir, panes, None)
}

fn default_shell_args(program: &str, existing_args: &[String], is_macos: bool) -> Vec<String> {
    if !is_macos || !existing_args.is_empty() {
        return existing_args.to_vec();
    }
    let base = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    if matches!(base.as_str(), "zsh" | "bash" | "fish" | "ksh" | "tcsh" | "csh") {
        vec!["-l".to_string()]
    } else {
        Vec::new()
    }
}

fn spawn_panes_with_size(
    pty: &PtyManager,
    runtime_dir: &Path,
    panes: &[Pane],
    initial_size: Option<(u16, u16)>,
) -> Option<u32> {
    let (cols, rows) = initial_size
        .map(|(c, r)| (c.clamp(10, 512), r.clamp(4, 256)))
        .unwrap_or((100, 30));
    let mut first_pid = None;
    for pane in panes {
        let mut env = pane_spawn_env(runtime_dir, pane);
        let base_args = default_shell_args(&pane.program, &pane.args, cfg!(target_os = "macos"));
        let args = auto_wire_harness_spawn(runtime_dir, pane, &pane.program, &base_args, &mut env);
        let spec = PtySpawnSpec {
            seat_id: pane.seat_id.clone(),
            program: pane.program.clone(),
            args,
            cwd: PathBuf::from(if pane.cwd.is_empty() { default_cwd() } else { pane.cwd.clone() }),
            cols,
            rows,
            env,
            env_remove: Vec::new(),
            sandbox: None,
        };
        if let Ok(pid) = pty.spawn(spec) {
            if first_pid.is_none() {
                first_pid = pid;
            }
            if !pane.screen.is_empty() {
                pty.replay_history(&pane.seat_id, &pane.screen.join("\n"));
            }
        }
    }
    first_pid
}

pub fn to_json(doc: &SessionDoc) -> Value {
    serde_json::to_value(doc).unwrap_or_else(|_| json!({}))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub target: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub tab_id: String,
    pub tab_name: String,
    pub pane_id: String,
    pub pane_name: String,
    pub seat_id: String,
    pub cwd: String,
    pub program: String,
}

fn make_resolved(ws: &Workspace, tab: &Tab, pane: &Pane) -> ResolvedTarget {
    ResolvedTarget {
        target: format!("{}:{}:{}", ws.id, tab.id, pane.id),
        workspace_id: ws.id.clone(),
        workspace_name: ws.name.clone(),
        tab_id: tab.id.clone(),
        tab_name: tab.name.clone(),
        pane_id: pane.id.clone(),
        pane_name: pane.name.clone(),
        seat_id: pane.seat_id.clone(),
        cwd: if pane.cwd.is_empty() {
            ws.cwd.clone()
        } else {
            pane.cwd.clone()
        },
        program: pane.program.clone(),
    }
}

/// Resolve a target preferring panes inside the caller's own workspace when semantic names
/// (e.g. `architect`, `backend`, `security`) exist in multiple workspaces.
/// Matches a semantic pane name against a short role target (e.g. `oc-architect` matches `architect`,
/// `claude-backend` matches `backend`) without false-matching unrelated substrings like `architecture`.
fn pane_name_matches_role(pane_name: &str, target: &str) -> bool {
    let pn = pane_name.trim();
    let t = target.trim();
    if pn.is_empty() || t.is_empty() {
        return false;
    }
    if pn.eq_ignore_ascii_case(t) {
        return true;
    }
    let pn_l = pn.to_ascii_lowercase();
    let t_l = t.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "oc-",
        "opencode-",
        "claude-",
        "codex-",
        "grok-",
        "agy-",
        "cursor-",
        "gemini-",
        "agent-",
        "worker-",
        "sub-",
    ];
    for pfx in PREFIXES {
        if let Some(rest) = pn_l.strip_prefix(pfx)
            && rest == t_l
        {
            return true;
        }
        if let Some(rest) = t_l.strip_prefix(pfx)
            && rest == pn_l
        {
            return true;
        }
    }
    // Also match exact suffix after `-` or `_` (e.g. `team-architect` -> `architect`) when query has >= 3 chars
    if t_l.len() >= 3
        && (pn_l.ends_with(&format!("-{t_l}")) || pn_l.ends_with(&format!("_{t_l}")))
    {
        return true;
    }
    false
}

/// Returns true if a pane name is empty or a generic shell/harness default that `whoami` may safely rename.
pub fn is_generic_pane_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    n.is_empty()
        || n.chars().all(|c| c.is_ascii_digit())
        || matches!(
            n.as_str(),
            "sh" | "bash"
                | "zsh"
                | "fish"
                | "shell"
                | "terminal"
                | "pane"
                | "opencode"
                | "claude"
                | "codex"
                | "grok"
                | "agy"
                | "cursor-agent"
        )
}

pub fn resolve_target_for_caller(
    doc: &SessionDoc,
    caller_seat_id: Option<&str>,
    raw_target: &str,
) -> Option<ResolvedTarget> {
    let target = raw_target.trim();
    if target.is_empty() {
        return None;
    }
    let caller_clean = caller_seat_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(caller_sid) = caller_clean {
        // Locate caller's workspace
        let caller_ws = doc.workspaces.iter().find(|w| {
            w.tabs
                .iter()
                .any(|t| t.panes.iter().any(|p| p.seat_id.eq_ignore_ascii_case(caller_sid)))
        });
        if let Some(ws) = caller_ws {
            // 1. Exact pane.name match inside caller's workspace (prefer non-self, most recent if duplicate)
            let mut ws_pane_matches = Vec::new();
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    if !pane.name.trim().is_empty()
                        && pane.name.trim().eq_ignore_ascii_case(target)
                        && !pane.seat_id.eq_ignore_ascii_case(caller_sid)
                    {
                        ws_pane_matches.push(make_resolved(ws, tab, pane));
                    }
                }
            }
            if !ws_pane_matches.is_empty() {
                return ws_pane_matches.pop();
            }
            // 2. Unambiguous role/harness-prefix match inside caller's workspace (e.g. `architect` -> `oc-architect`)
            let mut ws_role_matches = Vec::new();
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    if !pane.seat_id.eq_ignore_ascii_case(caller_sid)
                        && pane_name_matches_role(&pane.name, target)
                    {
                        ws_role_matches.push(make_resolved(ws, tab, pane));
                    }
                }
            }
            if ws_role_matches.len() == 1 {
                return ws_role_matches.into_iter().next();
            }
            // 3. Exact tab.name or program match inside caller's workspace
            let mut ws_tab_matches = Vec::new();
            for tab in &ws.tabs {
                for pane in &tab.panes {
                    if !pane.seat_id.eq_ignore_ascii_case(caller_sid)
                        && (tab.name.eq_ignore_ascii_case(target)
                            || pane.program.eq_ignore_ascii_case(target))
                    {
                        ws_tab_matches.push(make_resolved(ws, tab, pane));
                    }
                }
            }
            if ws_tab_matches.len() == 1 {
                return ws_tab_matches.into_iter().next();
            }
        }
    }
    resolve_target_excluding(doc, raw_target, caller_clean)
}

/// Build a `seat_id -> semantic display name` lookup map from `SessionDoc`.
pub fn seat_display_names(doc: &SessionDoc) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                let label = if !pane.name.trim().is_empty() {
                    pane.name.trim().to_string()
                } else if !tab.name.trim().is_empty() && tab.name != "1" {
                    tab.name.trim().to_string()
                } else {
                    pane.seat_id.clone()
                };
                map.insert(pane.seat_id.clone(), label);
            }
        }
    }
    map
}

/// Resolve any pane target against the durable session:
///  1. Direct `seat_id` (`pane-6`) or `pane.id` (`p6`)
///  2. Canonical 3-part stable ID (`w1:t5:p6`)
///  3. 1-based positional coordinate (`1:2:1` = 1st workspace, 2nd tab, 1st pane)
///  4. Herdr-style 2-part handle (`w1:p6` or `w1:t5` / `machine:Codex`)
///  5. Unique tab/agent name (`Codex`, `Claude`, `OpenCode`)
pub fn resolve_target(doc: &SessionDoc, raw_target: &str) -> Option<ResolvedTarget> {
    resolve_target_excluding(doc, raw_target, None)
}

fn resolve_target_excluding(
    doc: &SessionDoc,
    raw_target: &str,
    exclude_seat_id: Option<&str>,
) -> Option<ResolvedTarget> {
    let raw = raw_target.trim();
    if raw.is_empty() {
        return None;
    }

    // Strip leading machine prefix if a 4-part `m<id>:w<id>:t<id>:p<id>` reached the local daemon
    let parts_raw: Vec<&str> = raw.split(':').collect();
    let target_owned: String;
    let target = if parts_raw.len() == 4 {
        target_owned = format!("{}:{}:{}", parts_raw[1], parts_raw[2], parts_raw[3]);
        target_owned.as_str()
    } else {
        raw
    };

    // 1. Direct seat_id or globally-unique pane_id match (case-insensitive)
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                if pane.seat_id.eq_ignore_ascii_case(target)
                    || pane.id.eq_ignore_ascii_case(target)
                {
                    return Some(make_resolved(ws, tab, pane));
                }
            }
        }
    }

    let parts: Vec<&str> = target.split(':').collect();

    // 2. 3-part targets: canonical `w<id>:t<id>:p<id>`, 1-based positional `1:2:1`, or names
    if parts.len() == 3 {
        let (w_raw, t_raw, p_raw) = (parts[0], parts[1], parts[2]);

        // 2a. Exact immutable IDs first (case-insensitive)
        if let Some(ws) = doc
            .workspaces
            .iter()
            .find(|w| w.id.eq_ignore_ascii_case(w_raw))
            && let Some(tab) = ws.tabs.iter().find(|t| t.id.eq_ignore_ascii_case(t_raw))
            && let Some(pane) = tab
                .panes
                .iter()
                .find(|p| p.id.eq_ignore_ascii_case(p_raw) || p.seat_id.eq_ignore_ascii_case(p_raw))
        {
            return Some(make_resolved(ws, tab, pane));
        }

        // 2b. If a pane moved tabs/workspaces, fall back to globally-unique p<id> match so locked pane IDs still resolve!
        if p_raw.len() >= 3
            && (p_raw.starts_with('p') || p_raw.starts_with('P'))
        {
            for ws in &doc.workspaces {
                for tab in &ws.tabs {
                    if let Some(pane) = tab.panes.iter().find(|p| p.id.eq_ignore_ascii_case(p_raw)) {
                        return Some(make_resolved(ws, tab, pane));
                    }
                }
            }
        }

        // 2b. Pure 1-based positional coordinates (`1:2:1`)
        if let (Ok(wi), Ok(ti), Ok(pi)) = (
            w_raw.parse::<usize>(),
            t_raw.parse::<usize>(),
            p_raw.parse::<usize>(),
        ) && wi >= 1
            && ti >= 1
            && pi >= 1
            && let Some(ws) = doc.workspaces.get(wi - 1)
            && let Some(tab) = ws.tabs.get(ti - 1)
            && let Some(pane) = tab.panes.get(pi - 1)
        {
            return Some(make_resolved(ws, tab, pane));
        }

        // 2c. Prefixed/named fallback
        let w_id = if w_raw.chars().all(|c| c.is_ascii_digit()) && !w_raw.is_empty() {
            format!("w{w_raw}")
        } else {
            w_raw.to_string()
        };
        let t_id = if t_raw.chars().all(|c| c.is_ascii_digit()) && !t_raw.is_empty() {
            format!("t{t_raw}")
        } else {
            t_raw.to_string()
        };
        let p_id = if p_raw.chars().all(|c| c.is_ascii_digit()) && !p_raw.is_empty() {
            format!("p{p_raw}")
        } else {
            p_raw.to_string()
        };

        let ws = doc
            .workspaces
            .iter()
            .find(|w| w.id == w_id || w.name.eq_ignore_ascii_case(w_raw))?;
        let tab = ws
            .tabs
            .iter()
            .find(|t| t.id == t_id || t.name.eq_ignore_ascii_case(t_raw))?;
        let pane = tab
            .panes
            .iter()
            .find(|p| p.id == p_id || p.seat_id == p_raw)
            .or_else(|| {
                p_raw
                    .parse::<usize>()
                    .ok()
                    .and_then(|pi| pi.checked_sub(1))
                    .and_then(|idx| tab.panes.get(idx))
            })?;
        return Some(make_resolved(ws, tab, pane));
    }

    // 3. 2-part targets: Herdr `w1:p6`, tab `w1:t5`, positional `1:2`, or `machine:Codex`
    if parts.len() == 2 {
        let (w_raw, second_raw) = (parts[0], parts[1]);
        let ws = if let Ok(wi) = w_raw.parse::<usize>() {
            wi.checked_sub(1)
                .and_then(|idx| doc.workspaces.get(idx))
                .or_else(|| doc.workspaces.iter().find(|w| w.id == format!("w{w_raw}")))
        } else {
            doc.workspaces
                .iter()
                .find(|w| w.id == w_raw || w.name.eq_ignore_ascii_case(w_raw))
        }?;

        for tab in &ws.tabs {
            if let Some(pane) = tab
                .panes
                .iter()
                .find(|p| p.id == second_raw || p.seat_id == second_raw)
            {
                return Some(make_resolved(ws, tab, pane));
            }
        }
        let tab = ws
            .tabs
            .iter()
            .find(|t| t.id == second_raw || t.name.eq_ignore_ascii_case(second_raw))
            .or_else(|| {
                second_raw.parse::<usize>().ok().and_then(|ti| {
                    ti.checked_sub(1)
                        .and_then(|idx| ws.tabs.get(idx))
                        .or_else(|| ws.tabs.iter().find(|t| t.id == format!("t{second_raw}")))
                })
            })?;
        let pane = tab.panes.get(tab.focused).or_else(|| tab.panes.first())?;
        return Some(make_resolved(ws, tab, pane));
    }

    // 4. Semantic pane name match (exact first, preferring most recent if duplicates exist across retries;
    //    then unambiguous harness-prefix/role match like `architect` -> `oc-architect`; then unique tab/program)
    let mut exact_pane_matches = Vec::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                if exclude_seat_id.is_some_and(|ex| pane.seat_id.eq_ignore_ascii_case(ex)) {
                    continue;
                }
                if !pane.name.trim().is_empty() && pane.name.trim().eq_ignore_ascii_case(target) {
                    exact_pane_matches.push(make_resolved(ws, tab, pane));
                }
            }
        }
    }
    if !exact_pane_matches.is_empty() {
        return exact_pane_matches.pop();
    }

    let mut role_pane_matches = Vec::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                if exclude_seat_id.is_some_and(|ex| pane.seat_id.eq_ignore_ascii_case(ex)) {
                    continue;
                }
                if pane_name_matches_role(&pane.name, target) {
                    role_pane_matches.push(make_resolved(ws, tab, pane));
                }
            }
        }
    }
    if role_pane_matches.len() == 1 {
        return role_pane_matches.into_iter().next();
    }

    let mut matches = Vec::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                if exclude_seat_id.is_some_and(|ex| pane.seat_id.eq_ignore_ascii_case(ex)) {
                    continue;
                }
                if tab.name.eq_ignore_ascii_case(target)
                    || pane.program.eq_ignore_ascii_case(target)
                {
                    matches.push(make_resolved(ws, tab, pane));
                }
            }
        }
    }
    if matches.len() == 1 {
        return matches.into_iter().next();
    }

    None
}

pub fn list_panes(data_dir: &Path, pty: &PtyManager) -> Value {
    let doc = load(data_dir);
    let mut panes = Vec::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
                panes.push(json!({
                    "target": format!("{}:{}:{}", ws.id, tab.id, pane.id),
                    "workspace_id": ws.id,
                    "workspace_name": ws.name,
                    "tab_id": tab.id,
                    "tab_name": tab.name,
                    "pane_id": pane.id,
                    "seat_id": pane.seat_id,
                    "name": pane.name,
                    "program": pane.program,
                    "cwd": if pane.cwd.is_empty() { &ws.cwd } else { &pane.cwd },
                    "alive": pty.is_alive(&pane.seat_id),
                    "pid": pty.pid(&pane.seat_id),
                }));
            }
        }
    }
    json!({ "panes": panes })
}

pub fn get_pane(data_dir: &Path, pty: &PtyManager, target: &str) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    Ok(json!({
        "target": resolved.target,
        "workspace_id": resolved.workspace_id,
        "workspace_name": resolved.workspace_name,
        "tab_id": resolved.tab_id,
        "tab_name": resolved.tab_name,
        "pane_id": resolved.pane_id,
        "seat_id": resolved.seat_id,
        "program": resolved.program,
        "cwd": resolved.cwd,
        "alive": pty.is_alive(&resolved.seat_id),
    }))
}

/// Options for non-disruptive full-pane screen reads (`session.pane.read`).
#[derive(Debug, Clone)]
pub struct PaneReadOpts {
    /// `"auto" | "visible" | "recent" | "recent_unwrapped" | "all" | "transcript"`
    pub source: String,
    /// `"text" | "ansi"`
    pub format: String,
    pub lines: Option<usize>,
    pub offset: Option<usize>,
    pub all: bool,
    /// Opt-in active SGR mouse-wheel harvest on alt-screen panes (default `false`: ZERO scrolling!).
    pub harvest_alt_screen: bool,
    /// Optional case-insensitive search query (supports `|` alternation) across the entire
    /// non-disruptive session history before slicing, returning only matching lines + context!
    pub query: Option<String>,
    /// Number of surrounding context lines around each `query` match (default 2, max 20).
    pub context_lines: usize,
    /// Unwrap viewport-wrapped alt-screen prose into clean logical lines & deduplicate adjacent fragments.
    pub logical_lines: bool,
    /// Strip TUI box-drawing borders and repeated status/keybind chrome lines.
    pub strip_chrome: bool,
}

impl Default for PaneReadOpts {
    fn default() -> Self {
        Self {
            source: "auto".to_string(),
            format: "text".to_string(),
            lines: None,
            offset: None,
            all: false,
            harvest_alt_screen: false,
            query: None,
            context_lines: 2,
            logical_lines: false,
            strip_chrome: false,
        }
    }
}

const MAX_PANE_READ_LINES: usize = 50_000;
const DEFAULT_RECENT_LINES: usize = 200;

fn normalize_read_source(raw: &str, all_flag: bool) -> &'static str {
    let norm = raw.trim().to_ascii_lowercase().replace('-', "_");
    match norm.as_str() {
        "visible" => "visible",
        "recent" => {
            if all_flag {
                "all"
            } else {
                "recent"
            }
        }
        "recent_unwrapped" | "unwrapped" => "recent_unwrapped",
        "all" | "scrollback" | "full" => "all",
        "transcript" => "transcript",
        _ => {
            if all_flag {
                "all"
            } else {
                "auto"
            }
        }
    }
}

fn read_seat_transcript_lines(
    store: Option<&lattice_storage::Storage>,
    seat_id: &str,
) -> Vec<String> {
    let Some(st) = store else {
        return Vec::new();
    };
    let Ok((mut spans, _)) =
        st.list_traces_filtered(None, None, None, Some(seat_id), None, None, None, None, 200)
    else {
        return Vec::new();
    };
    if spans.is_empty() {
        return Vec::new();
    }
    // Order oldest -> newest so transcript reads naturally top-to-bottom.
    spans.sort_by_key(|s| {
        s.get("started_at_ms")
            .or_else(|| s.get("created_at_ms"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });

    // 1) If a span carries a confined native JSONL transcript_path (Claude/Grok/Agy), parse its turns.
    for sp in spans.iter().rev() {
        let tp = sp
            .get("attributes")
            .and_then(|a| a.get("transcript_path"))
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty());
        if let Some(path_str) = tp {
            let parsed = read_confined_jsonl_transcript_lines(path_str);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }

    // 2) Fallback to structured trace spans recorded in Fjall (works for all 5 harnesses: Claude/Codex/OpenCode/Grok/Agy).
    let mut lines: Vec<String> = Vec::new();
    let mut last_prompt = String::new();
    let mut last_output = String::new();
    for sp in &spans {
        let kind = sp.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind.starts_with("tool.") {
            continue;
        }
        if let Some(inp) = sp
            .get("input")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && inp != last_prompt
        {
            lines.push(format!("[user] {inp}"));
            last_prompt = inp.to_string();
        }
        if let Some(out) = sp
            .get("output")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && out != last_output
        {
            for l in out.lines() {
                lines.push(l.trim_end().to_string());
            }
            last_output = out.to_string();
        }
    }
    lines
}

fn read_confined_jsonl_transcript_lines(path_str: &str) -> Vec<String> {
    let p = Path::new(path_str);
    let Ok(canon) = fs::canonicalize(p) else {
        return Vec::new();
    };
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let allowed_roots = [
        home.join(".claude/projects"),
        home.join(".grok/agent-host"),
        home.join(".gemini/antigravity-cli/brain"),
        home.join(".codex"),
    ];
    let confined = allowed_roots.iter().any(|root| {
        fs::canonicalize(root)
            .map(|cr| canon.starts_with(&cr))
            .unwrap_or(false)
    });
    if !confined {
        return Vec::new();
    }
    let Ok(meta) = fs::symlink_metadata(&canon) else {
        return Vec::new();
    };
    if !meta.file_type().is_file() || meta.len() > 16 * 1024 * 1024 {
        return Vec::new();
    }
    let Ok(raw) = fs::read_to_string(&canon) else {
        return Vec::new();
    };

    let mut out: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let role = v
            .get("role")
            .or_else(|| v.get("type"))
            .or_else(|| v.get("message").and_then(|m| m.get("role")))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(role, "user" | "assistant") {
            continue;
        }
        let content_val = v
            .get("message")
            .and_then(|m| m.get("content"))
            .or_else(|| v.get("content"));
        let mut text_parts: Vec<String> = Vec::new();
        match content_val {
            Some(Value::String(s)) if !s.trim().is_empty() => text_parts.push(s.clone()),
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        text_parts.push(t.to_string());
                    }
                }
            }
            _ => {}
        }
        if !text_parts.is_empty() {
            let joined = text_parts.join("\n");
            let mut first = true;
            for l in joined.lines() {
                if first {
                    out.push(format!("[{role}] {}", l.trim_end()));
                    first = false;
                } else {
                    out.push(l.trim_end().to_string());
                }
            }
        }
    }
    out
}

fn opt_in_harvest_alt_screen(pty: &PtyManager, seat_id: &str) -> Vec<String> {
    // Explicitly opt-in ONLY (`harvest_alt_screen: true`). Captures bounded wheel-up frames
    // and ALWAYS scrolls back to bottom before returning.
    let mut frames: Vec<Vec<String>> = Vec::new();
    if let Ok((cur, _)) = pty.read_history(
        seat_id,
        ReadHistoryOpts {
            format: HistoryFormat::Text,
            unwrap: false,
            visible_only: true,
        },
    ) {
        frames.push(cur.lines);
    }
    let steps = 5usize;
    let mut stepped = 0usize;
    for _ in 0..steps {
        if pty.scroll(seat_id, -5, 10, 10).is_err() {
            break;
        }
        stepped += 1;
        std::thread::sleep(std::time::Duration::from_millis(60));
        if let Ok((snap, _)) = pty.read_history(
            seat_id,
            ReadHistoryOpts {
                format: HistoryFormat::Text,
                unwrap: false,
                visible_only: true,
            },
        ) {
            if frames.last().is_some_and(|prev| prev == &snap.lines) {
                break;
            }
            frames.push(snap.lines);
        }
    }
    // Always restore back to bottom!
    for _ in 0..stepped {
        let _ = pty.scroll(seat_id, 5, 10, 10);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = pty.scroll(seat_id, i32::MAX, 10, 10);

    // Stitch oldest (topmost) -> newest (bottom) using AltScreenHistoryRing.
    let mut ring = AltScreenHistoryRing::default();
    for f in frames.into_iter().rev() {
        ring.ingest_frame(&f);
    }
    ring.snapshot_lines()
}

#[allow(dead_code)]
pub fn read_pane(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    max_lines: Option<usize>,
) -> Result<Value, String> {
    read_pane_with_opts(
        data_dir,
        pty,
        None,
        target,
        PaneReadOpts {
            lines: max_lines,
            ..Default::default()
        },
    )
}

pub fn read_pane_with_opts(
    data_dir: &Path,
    pty: &PtyManager,
    store: Option<&lattice_storage::Storage>,
    target: &str,
    opts: PaneReadOpts,
) -> Result<Value, String> {
    let doc = load_arc(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;

    let source = normalize_read_source(&opts.source, opts.all);
    let format_is_ansi = opts.format.trim().eq_ignore_ascii_case("ansi")
        || opts.format.trim().eq_ignore_ascii_case("vt");
    let format_str = if format_is_ansi { "ansi" } else { "text" };
    let history_format = if format_is_ansi {
        HistoryFormat::Ansi
    } else {
        HistoryFormat::Text
    };
    let unwrap = source == "recent_unwrapped";
    let visible_only = source == "visible";

    let mut alt_screen = false;
    let mut scrollback_lines = 0usize;
    let mut viewport_rows = 0usize;
    let mut resolved_source = "visible";

    let mut all_lines: Vec<String> = if source == "transcript" {
        let tlines = read_seat_transcript_lines(store, &resolved.seat_id);
        if !tlines.is_empty() {
            resolved_source = "transcript";
            if let Ok((h, _)) = pty.read_history(
                &resolved.seat_id,
                ReadHistoryOpts {
                    format: HistoryFormat::Text,
                    unwrap: false,
                    visible_only: true,
                },
            ) {
                alt_screen = h.alt_screen;
                scrollback_lines = h.scrollback_lines;
                viewport_rows = h.viewport_rows;
            }
            tlines
        } else {
            // Fall back cleanly to non-disruptive emulator history if no transcript exists yet.
            match pty.read_history(
                &resolved.seat_id,
                ReadHistoryOpts {
                    format: history_format,
                    unwrap,
                    visible_only: false,
                },
            ) {
                Ok((h, _)) => {
                    alt_screen = h.alt_screen;
                    scrollback_lines = h.scrollback_lines;
                    viewport_rows = h.viewport_rows;
                    resolved_source = if h.used_passive_alt_ring {
                        "alt_screen_passive"
                    } else if !h.alt_screen && h.scrollback_lines > 0 {
                        "scrollback"
                    } else {
                        "visible"
                    };
                    h.lines
                }
                Err(_) => fallback_saved_screen(&doc, &resolved.seat_id),
            }
        }
    } else {
        match pty.read_history(
            &resolved.seat_id,
            ReadHistoryOpts {
                format: history_format,
                unwrap,
                visible_only,
            },
        ) {
            Ok((h, _)) => {
                alt_screen = h.alt_screen;
                scrollback_lines = h.scrollback_lines;
                viewport_rows = h.viewport_rows;
                let mut lines = h.lines;
                if visible_only {
                    resolved_source = "visible";
                } else if h.alt_screen {
                    if h.used_passive_alt_ring {
                        resolved_source = "alt_screen_passive";
                    } else {
                        resolved_source = "visible";
                    }
                    // On alt-screen panes, serve the passive stitched ring buffer strictly
                    // in-memory (<1ms SLA) for `auto`/`recent`/`all`; only perform the heavier
                    // Fjall/disk transcript scan when the live buffer is empty (or when the
                    // caller explicitly requests `source == "transcript"` above).
                    if !format_is_ansi && lines.is_empty() {
                        let tlines = read_seat_transcript_lines(store, &resolved.seat_id);
                        if !tlines.is_empty() {
                            lines = tlines;
                            resolved_source = "transcript";
                        }
                    }
                    // Strictly opt-in active wheel harvest (default FALSE!)
                    if opts.harvest_alt_screen
                        && resolved_source != "transcript"
                        && !format_is_ansi
                    {
                        let harvested = opt_in_harvest_alt_screen(pty, &resolved.seat_id);
                        if harvested.len() >= lines.len() && !harvested.is_empty() {
                            lines = harvested;
                            resolved_source = "alt_screen_harvest";
                        }
                    }
                } else if h.scrollback_lines > 0 || lines.len() > h.viewport_rows {
                    resolved_source = "scrollback";
                } else {
                    resolved_source = "visible";
                }
                lines
            }
            Err(_) => {
                let saved = fallback_saved_screen(&doc, &resolved.seat_id);
                viewport_rows = saved.len();
                saved
            }
        }
    };

    while all_lines.last().is_some_and(|l| l.trim().is_empty()) {
        all_lines.pop();
    }

    if !format_is_ansi && opts.strip_chrome {
        all_lines = strip_tui_chrome_lines(all_lines);
    }
    if !format_is_ansi && (opts.logical_lines || (alt_screen && unwrap)) {
        all_lines = unwrap_alt_screen_lines(all_lines);
    }

    let total_lines = all_lines.len();
    let query_clean = opts
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Enhanced surpass-Herdr mode: context-window-safe full-history search with surrounding context!
    if let Some(q_raw) = query_clean {
        let terms: Vec<String> = q_raw
            .split('|')
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let ctx = opts.context_lines.min(20);
        let mut matched_indices: Vec<usize> = Vec::new();
        for (idx, line) in all_lines.iter().enumerate() {
            let low = line.to_ascii_lowercase();
            if terms.iter().any(|t| low.contains(t.as_str())) {
                matched_indices.push(idx);
            }
        }
        let match_count = matched_indices.len();
        let mut include = vec![false; total_lines];
        for &m in &matched_indices {
            let lo = m.saturating_sub(ctx);
            let hi = (m + ctx + 1).min(total_lines);
            for slot in &mut include[lo..hi] {
                *slot = true;
            }
        }
        let limit = opts.lines.unwrap_or(200).min(MAX_PANE_READ_LINES);
        let mut out_lines: Vec<String> = Vec::new();
        let mut prev_included: Option<usize> = None;
        let mut truncated = false;
        for (idx, line) in all_lines.iter().enumerate() {
            if !include[idx] {
                continue;
            }
            if out_lines.len() >= limit {
                truncated = true;
                break;
            }
            if let Some(prev) = prev_included
                && idx > prev + 1
                && !out_lines.is_empty()
            {
                out_lines.push("---".to_string());
            }
            out_lines.push(format!("L{}: {}", idx + 1, line));
            prev_included = Some(idx);
        }
        let matched_line_numbers: Vec<usize> =
            matched_indices.iter().take(200).map(|i| i + 1).collect();
        let text = out_lines.join("\n");
        return Ok(json!({
            "target": resolved.target,
            "seat_id": resolved.seat_id,
            "program": resolved.program,
            "source": source,
            "resolved_source": resolved_source,
            "format": format_str,
            "alt_screen": alt_screen,
            "non_disruptive": !opts.harvest_alt_screen,
            "total_lines": total_lines,
            "scrollback_lines": scrollback_lines,
            "viewport_rows": viewport_rows,
            "query": q_raw,
            "context_lines": ctx,
            "match_count": match_count,
            "matched_line_numbers": matched_line_numbers,
            "truncated": truncated,
            "lines": out_lines,
            "text": text,
        }));
    }

    let (sliced, truncated) = if let Some(off) = opts.offset {
        let start = off.min(total_lines);
        let limit = opts
            .lines
            .unwrap_or(if opts.all || source == "all" {
                MAX_PANE_READ_LINES
            } else {
                DEFAULT_RECENT_LINES
            })
            .min(MAX_PANE_READ_LINES);
        let end = start.saturating_add(limit).min(total_lines);
        let trunc = start > 0 || end < total_lines;
        (all_lines[start..end].to_vec(), trunc)
    } else if let Some(limit) = opts.lines {
        let cap = limit.min(MAX_PANE_READ_LINES);
        if total_lines > cap {
            (all_lines[total_lines - cap..].to_vec(), true)
        } else {
            (all_lines, false)
        }
    } else if matches!(source, "recent" | "recent_unwrapped") && !opts.all {
        if total_lines > DEFAULT_RECENT_LINES {
            (
                all_lines[total_lines - DEFAULT_RECENT_LINES..].to_vec(),
                true,
            )
        } else {
            (all_lines, false)
        }
    } else if total_lines > MAX_PANE_READ_LINES {
        (
            all_lines[total_lines - MAX_PANE_READ_LINES..].to_vec(),
            true,
        )
    } else {
        (all_lines, false)
    };

    Ok(json!({
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "program": resolved.program,
        "source": source,
        "resolved_source": resolved_source,
        "format": format_str,
        "alt_screen": alt_screen,
        "total_lines": total_lines,
        "scrollback_lines": scrollback_lines,
        "viewport_rows": viewport_rows,
        "truncated": truncated,
        "lines": sliced,
        "text": sliced.join("\n"),
    }))
}

fn fallback_saved_screen(doc: &SessionDoc, seat_id: &str) -> Vec<String> {
    doc.workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .flat_map(|t| t.panes.iter())
        .find(|p| p.seat_id == seat_id)
        .map(|p| p.screen.clone())
        .unwrap_or_default()
}

pub fn send_text(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    text: &str,
    bracketed: bool,
) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let payload = if bracketed {
        let clean = text
            .replace("\x1b[200~", "")
            .replace("\x1b[201~", "")
            .replace("\r\n", "\r")
            .replace('\n', "\r");
        format!("\x1b[200~{clean}\x1b[201~")
    } else {
        text.to_string()
    };
    pty.write_input(&resolved.seat_id, payload.as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "bytes": payload.len(),
    }))
}

pub fn encode_key_name(key: &str) -> Vec<u8> {
    match key.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" | "cr" => b"\r".to_vec(),
        "shift+enter" => b"\x1b\r".to_vec(),
        "tab" => b"\t".to_vec(),
        "shift+tab" | "btab" => b"\x1b[Z".to_vec(),
        "esc" | "escape" => b"\x1b".to_vec(),
        "backspace" | "bspace" => vec![0x7f],
        "space" => b" ".to_vec(),
        "up" | "arrowup" => b"\x1b[A".to_vec(),
        "down" | "arrowdown" => b"\x1b[B".to_vec(),
        "right" | "arrowright" => b"\x1b[C".to_vec(),
        "left" | "arrowleft" => b"\x1b[D".to_vec(),
        "home" => b"\x1b[H".to_vec(),
        "end" => b"\x1b[F".to_vec(),
        "pageup" | "pgup" => b"\x1b[5~".to_vec(),
        "pagedown" | "pgdn" => b"\x1b[6~".to_vec(),
        "ctrl+c" | "c-c" => vec![0x03],
        "ctrl+d" | "c-d" => vec![0x04],
        "ctrl+l" | "c-l" => vec![0x0c],
        "ctrl+u" | "c-u" => vec![0x15],
        "ctrl+z" | "c-z" => vec![0x1a],
        other => other.as_bytes().to_vec(),
    }
}

pub fn send_keys(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    keys: &[String],
) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let mut bytes = Vec::new();
    for key in keys {
        bytes.extend_from_slice(&encode_key_name(key));
    }
    pty.write_input(&resolved.seat_id, &bytes)
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "bytes": bytes.len(),
    }))
}

pub fn run_command(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    command: &str,
) -> Result<Value, String> {
    let text = format!("{command}\n");
    send_text(data_dir, pty, target, &text, false)
}

pub fn run_command_with_wait(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    command: &str,
    wait_ms: u64,
) -> Result<Value, String> {
    let clamped_wait = wait_ms.min(30_000);
    if clamped_wait == 0 {
        return run_command(data_dir, pty, target, command);
    }
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..10];
    let start_marker = format!("__LT_START_{nonce}__");
    let done_prefix = format!("__LT_DONE_{nonce}__:");
    let cmd_clean = command.trim_end_matches(['\r', '\n']);
    let wrapped = format!(
        "printf '\\n{start_marker}\\n'; {cmd_clean}\n__lt_rc=$?; printf '\\n{done_prefix}%d\\n' \"$__lt_rc\"\n"
    );
    let t0 = std::time::Instant::now();
    pty.write_input(&resolved.seat_id, wrapped.as_bytes())
        .map_err(|e| e.to_string())?;

    let deadline = t0 + std::time::Duration::from_millis(clamped_wait);
    loop {
        if let Ok((hist, _)) = pty.read_history(
            &resolved.seat_id,
            ReadHistoryOpts {
                format: HistoryFormat::Text,
                unwrap: true,
                visible_only: false,
            },
        ) {
            // Find the actual printed done marker (digits after prefix, not the echoed `%d` command)
            let done_pos = hist.lines.iter().rposition(|line| {
                let t = line.trim();
                t.strip_prefix(&done_prefix)
                    .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '-'))
            });
            if let Some(d_idx) = done_pos {
                let exit_code: Option<i32> = hist.lines[d_idx]
                    .trim()
                    .strip_prefix(&done_prefix)
                    .and_then(|s| s.parse::<i32>().ok());
                let start_pos = hist.lines[..d_idx]
                    .iter()
                    .rposition(|line| line.trim() == start_marker);
                let out_slice = if let Some(s_idx) = start_pos {
                    &hist.lines[s_idx + 1..d_idx]
                } else {
                    &hist.lines[d_idx.saturating_sub(200)..d_idx]
                };
                let mut captured: Vec<String> = out_slice.to_vec();
                while captured.last().is_some_and(|l| l.trim().is_empty()) {
                    captured.pop();
                }
                while captured.first().is_some_and(|l| l.trim().is_empty()) {
                    captured.remove(0);
                }
                let elapsed_ms = t0.elapsed().as_millis() as u64;
                return Ok(json!({
                    "ok": exit_code == Some(0),
                    "target": resolved.target,
                    "seat_id": resolved.seat_id,
                    "bytes": wrapped.len(),
                    "completed": true,
                    "timed_out": false,
                    "exit_code": exit_code,
                    "elapsed_ms": elapsed_ms,
                    "lines": captured,
                    "output": captured.join("\n"),
                }));
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // Timed out before sentinel arrived — return partial captured output cleanly
    let partial_lines: Vec<String> = pty
        .read_history(
            &resolved.seat_id,
            ReadHistoryOpts {
                format: HistoryFormat::Text,
                unwrap: true,
                visible_only: false,
            },
        )
        .map(|(h, _)| {
            if let Some(s_idx) = h.lines.iter().rposition(|l| l.trim() == start_marker) {
                h.lines[s_idx + 1..].to_vec()
            } else {
                h.lines.into_iter().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect()
            }
        })
        .unwrap_or_default();
    Ok(json!({
        "ok": false,
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "bytes": wrapped.len(),
        "completed": false,
        "timed_out": true,
        "exit_code": Value::Null,
        "elapsed_ms": t0.elapsed().as_millis() as u64,
        "lines": partial_lines,
        "output": partial_lines.join("\n"),
    }))
}

fn is_box_divider_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    trimmed.chars().all(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '─' | '━' | '═' | '│' | '┃' | '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼'
                    | '╭' | '╮' | '╰' | '╯' | '▀' | '▄' | '█' | '░' | '▒' | '▓' | '·' | '•'
                    | '-' | '=' | '_' | '~'
            )
    })
}

fn is_tui_chrome_footer(trimmed: &str) -> bool {
    let low = trimmed.to_ascii_lowercase();
    low.contains("shift+tab") && low.contains("ctrl+p")
        || low.contains("ctrl+p commands")
        || low.contains("ctrl+x m")
        || low == "? for shortcuts"
        || low.starts_with("ask anything")
        || (low.starts_with("build ") && low.contains("opencode"))
}

pub(crate) fn strip_tui_chrome_lines(lines: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut prev_blank = true;
    for raw in lines {
        let mut s = raw.trim().to_string();
        if s.starts_with('│') || s.starts_with('┃') {
            s = s.trim_start_matches(['│', '┃', ' ']).to_string();
        }
        if s.ends_with('│') || s.ends_with('┃') {
            s = s.trim_end_matches(['│', '┃', ' ']).to_string();
        }
        let trimmed = s.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                out.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        if is_box_divider_line(trimmed) || is_tui_chrome_footer(trimmed) {
            continue;
        }
        out.push(trimmed.to_string());
        prev_blank = false;
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out
}

fn starts_new_logical_block(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    let first = trimmed.chars().next().unwrap_or(' ');
    if matches!(
        first,
        '-' | '*' | '•' | '#' | '>' | '$' | '%' | '[' | '`' | '|' | '✓' | '✔' | '✗' | '×' | '→' | '├' | '└'
    ) {
        return true;
    }
    // Numbered list (`1. `, `2) `)
    let digits_end = trimmed.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
    if digits_end > 0
        && trimmed[digits_end..]
            .chars()
            .next()
            .is_some_and(|c| c == '.' || c == ')')
    {
        return true;
    }
    // Key-value header like `Status: ...` or `Output: ...`
    if let Some(colon) = trimmed.find(':')
        && colon > 0
        && colon <= 24
        && trimmed[..colon]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return true;
    }
    false
}

pub(crate) fn unwrap_alt_screen_lines(lines: Vec<String>) -> Vec<String> {
    // 1) Deduplicate consecutive identical non-empty lines from overlapping alt-screen frames
    let mut deduped: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        let trimmed = line.trim_end();
        if !trimmed.is_empty() && deduped.last().is_some_and(|p| p == trimmed) {
            continue;
        }
        deduped.push(trimmed.to_string());
    }
    // 2) Stitch hard-wrapped prose lines cleanly into logical lines
    let mut stitched: Vec<String> = Vec::with_capacity(deduped.len());
    for line in deduped {
        let cur_trim = line.trim();
        if cur_trim.is_empty() {
            if !stitched.last().is_some_and(|l| l.is_empty()) {
                stitched.push(String::new());
            }
            continue;
        }
        let should_join = stitched.last().is_some_and(|prev| {
            let pt = prev.trim();
            if pt.len() < 48 || starts_new_logical_block(cur_trim) {
                return false;
            }
            let last_ch = pt.chars().last().unwrap_or(' ');
            if matches!(last_ch, '.' | '!' | '?' | ':' | ';' | '}' | ']' | ')' | '`') {
                return false;
            }
            cur_trim
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || matches!(c, ',' | ')' | ']' | '/'))
        });
        if should_join {
            if let Some(prev) = stitched.last_mut() {
                if !prev.ends_with('-') && !prev.ends_with('/') {
                    prev.push(' ');
                }
                prev.push_str(cur_trim);
            }
        } else {
            stitched.push(line);
        }
    }
    stitched
}

pub fn resize_pane(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    cols: u16,
    rows: u16,
) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    pty.resize(&resolved.seat_id, cols.max(10), rows.max(4))
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "cols": cols.max(10),
        "rows": rows.max(4),
    }))
}

pub fn rename_workspace(data_dir: &Path, workspace_id: &str, name: &str) -> Result<Value, String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err("workspace name is required".into());
    }
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let ws = doc
        .workspaces
        .iter_mut()
        .find(|w| w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    ws.name = clean.chars().take(80).collect();
    let updated = ws.name.clone();
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "workspace_id": workspace_id, "name": updated }))
}

pub fn move_workspace(data_dir: &Path, workspace_id: &str, direction: &str) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let idx = doc
        .workspaces
        .iter()
        .position(|w| w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    let next = match direction {
        "up" | "left" => idx.saturating_sub(1),
        "down" | "right" => (idx + 1).min(doc.workspaces.len().saturating_sub(1)),
        _ => idx,
    };
    if next != idx {
        let item = doc.workspaces.remove(idx);
        doc.workspaces.insert(next, item);
        save(data_dir, &doc);
    }
    Ok(json!({ "ok": true, "workspace_id": workspace_id, "index": next }))
}

pub fn close_workspace(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let idx = doc
        .workspaces
        .iter()
        .position(|w| w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    let was_last = doc.workspaces.len() <= 1;
    let removed = doc.workspaces.remove(idx);
    retire_id(&mut doc, &removed.id);
    let mut seats = Vec::new();
    for t in &removed.tabs {
        retire_id(&mut doc, &t.id);
        for p in &t.panes {
            retire_id(&mut doc, &p.id);
            retire_id(&mut doc, &p.seat_id);
            seats.push(p.seat_id.clone());
        }
    }
    for seat in &seats {
        pty.kill(seat);
    }
    if was_last {
        let cwd = if removed.cwd.is_empty() {
            default_cwd()
        } else {
            removed.cwd.clone()
        };
        let ids: Vec<String> = doc.workspaces.iter().map(|w| w.id.clone()).collect();
        let new_ws_id = next_unique_id("w", &ids, &doc.retired_ids);
        let tab = new_tab(&doc, &cwd);
        let new_tab_id = tab.id.clone();
        let new_seat_id = tab.panes.first().map(|p| p.seat_id.clone());
        let ws = Workspace {
            id: new_ws_id.clone(),
            name: "shell".into(),
            cwd,
            active_tab: 0,
            tabs: vec![tab],
        };
        spawn_new_panes(pty, runtime_dir, &ws.tabs);
        doc.workspaces.push(ws);
        save(data_dir, &doc);
        return Ok(json!({
            "ok": true,
            "workspace_id": workspace_id,
            "closed_seats": seats,
            "respawned": true,
            "respawned_workspace_id": new_ws_id,
            "respawned_tab_id": new_tab_id,
            "respawned_seat_id": new_seat_id,
        }));
    }
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "workspace_id": workspace_id, "closed_seats": seats }))
}

pub fn rename_tab(
    data_dir: &Path,
    workspace_id: &str,
    tab_id: &str,
    name: &str,
) -> Result<Value, String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err("tab name is required".into());
    }
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let ws = doc
        .workspaces
        .iter_mut()
        .find(|w| workspace_id.is_empty() || w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    let tab = ws
        .tabs
        .iter_mut()
        .find(|t| t.id == tab_id)
        .ok_or_else(|| format!("tab '{tab_id}' not found"))?;
    tab.name = clean.chars().take(80).collect();
    let updated = tab.name.clone();
    let ws_id = ws.id.clone();
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "workspace_id": ws_id, "tab_id": tab_id, "name": updated }))
}

pub fn move_tab(
    data_dir: &Path,
    workspace_id: &str,
    tab_id: &str,
    target_workspace_id: Option<&str>,
    direction: Option<&str>,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let src_ws_idx = doc
        .workspaces
        .iter()
        .position(|w| workspace_id.is_empty() || w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    let tab_idx = doc.workspaces[src_ws_idx]
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or_else(|| format!("tab '{tab_id}' not found"))?;

    if let Some(dst_id) = target_workspace_id
        && !dst_id.is_empty()
        && dst_id != doc.workspaces[src_ws_idx].id
    {
        let dst_idx = doc
            .workspaces
            .iter()
            .position(|w| w.id == dst_id)
            .ok_or_else(|| format!("target workspace '{dst_id}' not found"))?;
        let tab = doc.workspaces[src_ws_idx].tabs.remove(tab_idx);
        doc.workspaces[dst_idx].tabs.push(tab);
        doc.workspaces[dst_idx].active_tab = doc.workspaces[dst_idx].tabs.len() - 1;
        if doc.workspaces[src_ws_idx].tabs.is_empty() {
            doc.workspaces.remove(src_ws_idx);
        } else {
            let max_i = doc.workspaces[src_ws_idx].tabs.len() - 1;
            doc.workspaces[src_ws_idx].active_tab = doc.workspaces[src_ws_idx].active_tab.min(max_i);
        }
        save(data_dir, &doc);
        return Ok(json!({ "ok": true, "tab_id": tab_id, "workspace_id": dst_id }));
    }

    let tabs = &mut doc.workspaces[src_ws_idx].tabs;
    let next = match direction.unwrap_or("") {
        "left" | "up" => tab_idx.saturating_sub(1),
        "right" | "down" => (tab_idx + 1).min(tabs.len().saturating_sub(1)),
        _ => tab_idx,
    };
    if next != tab_idx {
        let tab = tabs.remove(tab_idx);
        tabs.insert(next, tab);
        doc.workspaces[src_ws_idx].active_tab = next;
        save(data_dir, &doc);
    }
    let ws_id = doc.workspaces[src_ws_idx].id.clone();
    Ok(json!({ "ok": true, "workspace_id": ws_id, "tab_id": tab_id, "index": next }))
}

pub fn close_tab(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    tab_id: &str,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let ws_idx = doc
        .workspaces
        .iter()
        .position(|w| workspace_id.is_empty() || w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    let is_last_tab_in_last_ws =
        doc.workspaces[ws_idx].tabs.len() <= 1 && doc.workspaces.len() <= 1;
    let tab_idx = doc.workspaces[ws_idx]
        .tabs
        .iter()
        .position(|t| t.id == tab_id)
        .ok_or_else(|| format!("tab '{tab_id}' not found"))?;
    let removed = doc.workspaces[ws_idx].tabs.remove(tab_idx);
    retire_id(&mut doc, &removed.id);
    let mut seats = Vec::new();
    for p in &removed.panes {
        retire_id(&mut doc, &p.id);
        retire_id(&mut doc, &p.seat_id);
        seats.push(p.seat_id.clone());
    }
    let ws_id = doc.workspaces[ws_idx].id.clone();
    if is_last_tab_in_last_ws {
        let ws_cwd = if doc.workspaces[ws_idx].cwd.is_empty() {
            default_cwd()
        } else {
            doc.workspaces[ws_idx].cwd.clone()
        };
        let fresh = new_tab(&doc, &ws_cwd);
        let fresh_tab_id = fresh.id.clone();
        let fresh_seat_id = fresh.panes.first().map(|p| p.seat_id.clone());
        let fresh_panes = fresh.panes.clone();
        doc.workspaces[ws_idx].tabs.push(fresh);
        doc.workspaces[ws_idx].active_tab = 0;
        spawn_panes(pty, runtime_dir, &fresh_panes);
        save_fast(data_dir, &doc);
        drop(_write_guard);
        let pty_kill = pty.clone();
        let old_seats = seats.clone();
        let _ = std::thread::Builder::new()
            .name("lattice-close-last-tab".to_string())
            .spawn(move || {
                for seat in &old_seats {
                    pty_kill.kill(seat);
                }
            });
        return Ok(json!({
            "ok": true,
            "workspace_id": ws_id,
            "tab_id": tab_id,
            "closed_seats": seats,
            "respawned": true,
            "respawned_workspace_id": ws_id,
            "respawned_tab_id": fresh_tab_id,
            "respawned_seat_id": fresh_seat_id,
        }));
    }
    if doc.workspaces[ws_idx].tabs.is_empty() {
        let empty_ws = doc.workspaces.remove(ws_idx);
        retire_id(&mut doc, &empty_ws.id);
    } else {
        let max_i = doc.workspaces[ws_idx].tabs.len() - 1;
        doc.workspaces[ws_idx].active_tab = doc.workspaces[ws_idx].active_tab.min(max_i);
    }
    save_fast(data_dir, &doc);
    drop(_write_guard);
    for seat in &seats {
        pty.kill(seat);
    }
    Ok(json!({ "ok": true, "workspace_id": ws_id, "tab_id": tab_id, "closed_seats": seats }))
}

pub fn rename_pane(data_dir: &Path, target: &str, name: &str) -> Result<Value, String> {
    let clean = name.trim();
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let ws = doc
        .workspaces
        .iter_mut()
        .find(|w| w.id == resolved.workspace_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let tab = ws
        .tabs
        .iter_mut()
        .find(|t| t.id == resolved.tab_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let pane = tab
        .panes
        .iter_mut()
        .find(|p| p.id == resolved.pane_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    pane.name = clean.chars().take(80).collect();
    let updated = pane.name.clone();
    save(data_dir, &doc);
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "pane_id": resolved.pane_id,
        "name": updated
    }))
}

pub fn focus_pane(
    data_dir: &Path,
    workspace_id: &str,
    tab_id: Option<&str>,
    pane_id: Option<&str>,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let ws = doc
        .workspaces
        .iter_mut()
        .find(|w| w.id == workspace_id)
        .ok_or_else(|| format!("workspace '{workspace_id}' not found"))?;
    if let Some(tid) = tab_id
        && let Some(ti) = ws.tabs.iter().position(|t| t.id == tid)
    {
        ws.active_tab = ti;
    }
    if let Some(pid) = pane_id
        && let Some(tab) = ws.tabs.get_mut(ws.active_tab)
        && let Some(pi) = tab.panes.iter().position(|p| p.id == pid || p.seat_id == pid)
    {
        tab.focused = pi;
    }
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "workspace_id": workspace_id }))
}

pub fn close_pane(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    target: &str,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let ws_idx = doc
        .workspaces
        .iter()
        .position(|w| w.id == resolved.workspace_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let tab_idx = doc.workspaces[ws_idx]
        .tabs
        .iter()
        .position(|t| t.id == resolved.tab_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    if doc.workspaces[ws_idx].tabs[tab_idx].panes.len() <= 1 {
        // Closing the ONLY pane on the host: keep the same workspace & tab, spawn a fresh blank pane!
        if doc.workspaces[ws_idx].tabs.len() <= 1 && doc.workspaces.len() <= 1 {
            let removed = doc.workspaces[ws_idx].tabs[tab_idx].panes.remove(0);
            retire_id(&mut doc, &removed.id);
            retire_id(&mut doc, &removed.seat_id);
            let cwd = if !removed.cwd.is_empty() {
                removed.cwd.clone()
            } else if !doc.workspaces[ws_idx].cwd.is_empty() {
                doc.workspaces[ws_idx].cwd.clone()
            } else {
                default_cwd()
            };
            let pane_ids = all_pane_ids(&doc);
            let seat_ids = all_seat_ids(&doc);
            let fresh = pane_from(&pane_ids, &seat_ids, &doc.retired_ids, &cwd, "");
            let fresh_pane_id = fresh.id.clone();
            let fresh_seat_id = fresh.seat_id.clone();
            spawn_panes(pty, runtime_dir, &[fresh.clone()]);
            doc.workspaces[ws_idx].tabs[tab_idx].panes.push(fresh);
            doc.workspaces[ws_idx].tabs[tab_idx].focused = 0;
            save_fast(data_dir, &doc);
            drop(_write_guard);
            // Kill the old pane off the RPC critical path so /proc descendant scanning
            // and signal delivery never stall opening the replacement shell.
            let pty_kill = pty.clone();
            let old_seat = removed.seat_id.clone();
            let _ = std::thread::Builder::new()
                .name("lattice-close-last".to_string())
                .spawn(move || pty_kill.kill(&old_seat));
            return Ok(json!({
                "ok": true,
                "target": resolved.target,
                "closed_seats": [removed.seat_id],
                "respawned": true,
                "respawned_workspace_id": resolved.workspace_id,
                "respawned_tab_id": resolved.tab_id,
                "respawned_pane_id": fresh_pane_id,
                "respawned_seat_id": fresh_seat_id,
            }));
        }
        drop(_write_guard);
        return close_tab(data_dir, runtime_dir, pty, &resolved.workspace_id, &resolved.tab_id);
    }
    let panes = &mut doc.workspaces[ws_idx].tabs[tab_idx].panes;
    let p_idx = panes
        .iter()
        .position(|p| p.id == resolved.pane_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let removed = panes.remove(p_idx);
    let max_i = panes.len().saturating_sub(1);
    doc.workspaces[ws_idx].tabs[tab_idx].focused =
        doc.workspaces[ws_idx].tabs[tab_idx].focused.min(max_i);
    retire_id(&mut doc, &removed.id);
    retire_id(&mut doc, &removed.seat_id);
    save_fast(data_dir, &doc);
    drop(_write_guard);
    pty.kill(&removed.seat_id);
    Ok(json!({ "ok": true, "target": resolved.target, "closed_seats": [removed.seat_id] }))
}

pub fn move_pane(
    data_dir: &Path,
    target: &str,
    target_workspace_id: Option<&str>,
    direction: Option<&str>,
) -> Result<Value, String> {
    let _write_guard = session_write_lock();
    let mut doc = load_fresh(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let ws_idx = doc
        .workspaces
        .iter()
        .position(|w| w.id == resolved.workspace_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let tab_idx = doc.workspaces[ws_idx]
        .tabs
        .iter()
        .position(|t| t.id == resolved.tab_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;

    if let Some(dst_id) = target_workspace_id
        && !dst_id.is_empty()
        && dst_id != resolved.workspace_id
    {
        if doc.workspaces[ws_idx].tabs[tab_idx].panes.len() <= 1 {
            drop(_write_guard);
            return move_tab(data_dir, &resolved.workspace_id, &resolved.tab_id, Some(dst_id), None);
        }
        let dst_idx = doc
            .workspaces
            .iter()
            .position(|w| w.id == dst_id)
            .ok_or_else(|| format!("target workspace '{dst_id}' not found"))?;
        let p_idx = doc.workspaces[ws_idx].tabs[tab_idx]
            .panes
            .iter()
            .position(|p| p.id == resolved.pane_id)
            .ok_or_else(|| format!("pane target '{target}' not found"))?;
        let pane = doc.workspaces[ws_idx].tabs[tab_idx].panes.remove(p_idx);
        let tab_ids = all_tab_ids(&doc);
        let new_tab_id = next_unique_id("t", &tab_ids, &doc.retired_ids);
        let new_target = format!("{dst_id}:{new_tab_id}:{}", pane.id);
        let seat_id = pane.seat_id.clone();
        doc.workspaces[dst_idx].tabs.push(Tab {
            id: new_tab_id,
            name: pane.program.clone(),
            focused: 0,
            panes: vec![pane],
        });
        doc.workspaces[dst_idx].active_tab = doc.workspaces[dst_idx].tabs.len() - 1;
        save(data_dir, &doc);
        return Ok(json!({ "ok": true, "target": new_target, "seat_id": seat_id }));
    }

    let panes = &mut doc.workspaces[ws_idx].tabs[tab_idx].panes;
    let p_idx = panes
        .iter()
        .position(|p| p.id == resolved.pane_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let next = match direction.unwrap_or("") {
        "left" | "up" => p_idx.saturating_sub(1),
        "right" | "down" => (p_idx + 1).min(panes.len().saturating_sub(1)),
        _ => p_idx,
    };
    if next != p_idx {
        let pane = panes.remove(p_idx);
        panes.insert(next, pane);
        doc.workspaces[ws_idx].tabs[tab_idx].focused = next;
        save(data_dir, &doc);
    }
    Ok(json!({ "ok": true, "target": resolved.target, "index": next }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_target_supports_wtp_shorthand_and_seat_id() {
        let doc = SessionDoc {
            version: 1,
            retired_ids: vec![],
            workspaces: vec![Workspace {
                id: "w4k2".into(),
                name: "machine".into(),
                cwd: "/home/dev".into(),
                active_tab: 0,
                tabs: vec![Tab {
                    id: "t8x1".into(),
                    name: "opencode".into(),
                    focused: 0,
                    panes: vec![Pane {
                        id: "p5q9".into(),
                        seat_id: "pane-5q9".into(),
                        name: String::new(),
                        cwd: "/repo".into(),
                        program: "opencode".into(),
                        args: vec![],
                        screen: vec![],
                    }],
                }],
            }],
        };

        let a = resolve_target(&doc, "w4k2:t8x1:p5q9").unwrap();
        assert_eq!(a.seat_id, "pane-5q9");
        assert_eq!(a.target, "w4k2:t8x1:p5q9");

        // 4-part immutable m<id>:w<id>:t<id>:p<id> (case-insensitive)
        let m4 = resolve_target(&doc, "M9F2:W4K2:T8X1:P5Q9").unwrap();
        assert_eq!(m4.seat_id, "pane-5q9");

        // Moved pane lookup via globally-unique p<id> even if old w/t are passed
        let moved = resolve_target(&doc, "w999:t999:p5q9").unwrap();
        assert_eq!(moved.seat_id, "pane-5q9");

        // Positional fallback still works
        let b = resolve_target(&doc, "1:1:1").unwrap();
        assert_eq!(b.seat_id, "pane-5q9");

        let c = resolve_target(&doc, "pane-5q9").unwrap();
        assert_eq!(c.target, "w4k2:t8x1:p5q9");

        assert!(resolve_target(&doc, "w9zz:t9zz:p9zz").is_none());

        // Unique IDs never collide with active or retired IDs
        let mut seen = Vec::new();
        let retired = vec!["w000".to_string(), "p5q9".to_string()];
        for _ in 0..64 {
            let id = next_unique_id("p", &seen, &retired);
            assert!(id.starts_with('p') && id.len() >= 4);
            assert!(!seen.contains(&id) && !retired.contains(&id));
            seen.push(id);
        }
    }

    #[test]
    fn key_encoding_maps_common_tui_keys() {
        assert_eq!(encode_key_name("Enter"), b"\r");
        assert_eq!(encode_key_name("Shift+Enter"), b"\x1b\r");
        assert_eq!(encode_key_name("Ctrl+C"), vec![0x03]);
        assert_eq!(encode_key_name("Escape"), b"\x1b");
        assert_eq!(encode_key_name("Up"), b"\x1b[A");
    }

    #[test]
    fn closing_last_pane_tab_and_workspace_spawns_fresh_blank_replacement() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice-session-last-close-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let pty = PtyManager::new();
        let doc0 = ensure_default(&tmp, &tmp);
        let ws0 = doc0.workspaces[0].id.clone();
        let tab0 = doc0.workspaces[0].tabs[0].id.clone();
        let pane0 = doc0.workspaces[0].tabs[0].panes[0].id.clone();
        let seat0 = doc0.workspaces[0].tabs[0].panes[0].seat_id.clone();

        // 1) Closing the ONLY pane keeps same workspace & tab, creates fresh blank pane!
        let r_pane = close_pane(&tmp, &tmp, &pty, &format!("{ws0}:{tab0}:{pane0}")).unwrap();
        assert_eq!(r_pane["respawned"], json!(true));
        assert_eq!(r_pane["respawned_workspace_id"], json!(ws0));
        assert_eq!(r_pane["respawned_tab_id"], json!(tab0));
        assert_ne!(r_pane["respawned_seat_id"].as_str().unwrap(), seat0);

        // 2) Closing the ONLY tab keeps same workspace, creates fresh blank tab!
        let r_tab = close_tab(&tmp, &tmp, &pty, &ws0, &tab0).unwrap();
        assert_eq!(r_tab["respawned"], json!(true));
        assert_eq!(r_tab["respawned_workspace_id"], json!(ws0));
        assert_ne!(r_tab["respawned_tab_id"].as_str().unwrap(), tab0);

        // 3) Closing the ONLY workspace creates a fresh blank workspace!
        let r_ws = close_workspace(&tmp, &tmp, &pty, &ws0).unwrap();
        assert_eq!(r_ws["respawned"], json!(true));
        let new_ws = r_ws["respawned_workspace_id"].as_str().unwrap();
        assert_ne!(new_ws, ws0);
        let final_doc = load(&tmp);
        assert_eq!(final_doc.workspaces.len(), 1);
        assert_eq!(final_doc.workspaces[0].id, new_ws);

        pty.kill_all();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn open_returns_pid_and_cache_plus_capture_skip_unchanged_panes() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice-session-perf-opt-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let pty = PtyManager::new();

        // 1) open_workspace, open_tab, open_pane all return integer pid (> 1)
        let ws_res = open_workspace(&tmp, &tmp, &pty, "perf-ws", &tmp.display().to_string());
        let ws_id = ws_res["workspace_id"].as_str().unwrap().to_string();
        assert!(ws_res["pid"].as_u64().is_some_and(|pid| pid > 1));

        let tab_res = open_tab(&tmp, &tmp, &pty, &ws_id, "perf-tab", "sh").unwrap();
        let tab_id = tab_res["tab_id"].as_str().unwrap().to_string();
        assert!(tab_res["pid"].as_u64().is_some_and(|pid| pid > 1));

        let pane_res =
            open_pane(&tmp, &tmp, &pty, &ws_id, &tab_id, &tmp.display().to_string(), "sh").unwrap();
        let seat_id = pane_res["seat_id"].as_str().unwrap().to_string();
        assert!(pane_res["pid"].as_u64().is_some_and(|pid| pid > 1));

        // 2) RAM mtime cache serves identical SessionDoc and invalidates on disk rewrite
        let doc1 = load(&tmp);
        let doc2 = load(&tmp);
        assert_eq!(doc1.workspaces.len(), doc2.workspaces.len());
        assert_eq!(doc1.workspaces[0].id, ws_id);

        // 3) capture() updates screen when virtual output advances last_output_epoch_ms,
        // and skips snapshotting/saving when output timestamp hasn't changed.
        // Stop live `sh` processes first so asynchronous shell prompts cannot advance
        // `last_output_epoch_ms` between the two virtual-screen capture checks.
        pty.kill_all();
        pty.ensure_virtual_screen(&seat_id, 80, 24);
        pty.feed_virtual(&seat_id, b"hello perf world\r\n");
        capture(&tmp, &pty);
        let after_first = load(&tmp);
        let first_screen = after_first
            .workspaces
            .iter()
            .flat_map(|w| w.tabs.iter())
            .flat_map(|t| t.panes.iter())
            .find(|p| p.seat_id == seat_id)
            .unwrap()
            .screen
            .clone();
        assert!(first_screen.iter().any(|l| l.contains("hello perf world")));

        let mtime_before = fs::metadata(session_path(&tmp)).unwrap().modified().unwrap();
        capture(&tmp, &pty);
        let mtime_after = fs::metadata(session_path(&tmp)).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after);

        pty.kill_all();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_pane_with_opts_supports_scrollback_pagination_unwrap_ansi_and_transcript() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice-session-read-hist-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let pty = PtyManager::new();
        let ws = open_workspace(&tmp, &tmp, &pty, "hist-ws", &tmp.display().to_string());
        let seat_id = ws["seat_id"].as_str().unwrap().to_string();
        pty.kill_all();

        pty.ensure_virtual_screen(&seat_id, 24, 6);
        for i in 1..=260 {
            pty.feed_virtual(&seat_id, format!("hist-{i:03}\r\n").as_bytes());
        }
        pty.feed_virtual(&seat_id, b"123456789012345678901234WRAPPED_END\r\n");
        pty.feed_virtual(&seat_id, b"\x1b[36mCYAN_MARKER\x1b[0m\r\n");

        // 1) source=all reads full scrollback with zero scrolling
        let all_res = read_pane_with_opts(
            &tmp,
            &pty,
            None,
            &seat_id,
            PaneReadOpts {
                source: "all".into(),
                all: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(all_res["resolved_source"].as_str(), Some("scrollback"));
        assert_eq!(all_res["alt_screen"].as_bool(), Some(false));
        assert!(all_res["total_lines"].as_u64().unwrap() >= 250);
        assert_eq!(all_res["truncated"].as_bool(), Some(false));
        assert!(all_res["text"].as_str().unwrap().contains("hist-001"));
        assert!(all_res["text"].as_str().unwrap().contains("hist-260"));

        // 2) source=visible returns only the 6-row viewport
        let vis_res = read_pane_with_opts(
            &tmp,
            &pty,
            None,
            &seat_id,
            PaneReadOpts {
                source: "visible".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(vis_res["resolved_source"].as_str(), Some("visible"));
        assert!(vis_res["lines"].as_array().unwrap().len() <= 6);
        assert!(!vis_res["text"].as_str().unwrap().contains("hist-001"));

        // 3) pagination with offset + lines sets truncated=true accurately
        let page = read_pane_with_opts(
            &tmp,
            &pty,
            None,
            &seat_id,
            PaneReadOpts {
                source: "all".into(),
                offset: Some(10),
                lines: Some(25),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page["lines"].as_array().unwrap().len(), 25);
        assert_eq!(page["truncated"].as_bool(), Some(true));

        // 4) recent_unwrapped rejoins soft-wrapped rows
        let unw = read_pane_with_opts(
            &tmp,
            &pty,
            None,
            &seat_id,
            PaneReadOpts {
                source: "recent_unwrapped".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            unw["text"]
                .as_str()
                .unwrap()
                .contains("123456789012345678901234WRAPPED_END")
        );

        // 5) format=ansi preserves escape codes
        let ansi = read_pane_with_opts(
            &tmp,
            &pty,
            None,
            &seat_id,
            PaneReadOpts {
                source: "all".into(),
                format: "ansi".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ansi["format"].as_str(), Some("ansi"));
        assert!(ansi["text"].as_str().unwrap().contains("\x1b["));

        // 6) backwards-compatible read_pane wrapper still returns .lines & .text
        let compat = read_pane(&tmp, &pty, &seat_id, Some(10)).unwrap();
        assert_eq!(compat["lines"].as_array().unwrap().len(), 10);

        pty.kill_all();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_target_matches_harness_prefixed_roles_and_latest_duplicate_pane() {
        let doc = SessionDoc {
            version: 1,
            retired_ids: vec![],
            workspaces: vec![Workspace {
                id: "w100".into(),
                name: "L5-platform-core".into(),
                cwd: "/tmp".into(),
                active_tab: 0,
                tabs: vec![Tab {
                    id: "t100".into(),
                    name: "shell".into(),
                    focused: 0,
                    panes: vec![
                        Pane {
                            id: "p111".into(),
                            seat_id: "pane-111".into(),
                            name: "oc-architect".into(),
                            cwd: "/tmp".into(),
                            program: "sh".into(),
                            args: vec![],
                            screen: vec![],
                        },
                        Pane {
                            id: "p222".into(),
                            seat_id: "pane-222".into(),
                            name: "oc-backend".into(),
                            cwd: "/tmp".into(),
                            program: "sh".into(),
                            args: vec![],
                            screen: vec![],
                        },
                        Pane {
                            id: "p333".into(),
                            seat_id: "pane-333".into(),
                            name: "sub-backend-1".into(),
                            cwd: "/tmp".into(),
                            program: "sh".into(),
                            args: vec![],
                            screen: vec![],
                        },
                        Pane {
                            id: "p444".into(),
                            seat_id: "pane-444".into(),
                            name: "sub-backend-1".into(),
                            cwd: "/tmp".into(),
                            program: "sh".into(),
                            args: vec![],
                            screen: vec![],
                        },
                    ],
                }],
            }],
        };

        // 1) Short role name `architect` resolves cleanly to `oc-architect` for caller `pane-222`
        let arch = resolve_target_for_caller(&doc, Some("pane-222"), "architect").unwrap();
        assert_eq!(arch.seat_id, "pane-111");

        // 2) Short role name `backend` resolves cleanly to `oc-backend` for caller `pane-111`
        let back = resolve_target_for_caller(&doc, Some("pane-111"), "backend").unwrap();
        assert_eq!(back.seat_id, "pane-222");

        // 3) Partial non-token substrings MUST NOT false-match
        assert!(resolve_target_for_caller(&doc, Some("pane-222"), "arch").is_none());
        assert!(resolve_target_for_caller(&doc, Some("pane-222"), "architectur").is_none());

        // 4) Duplicate pane name (`sub-backend-1`) resolves to most recently opened pane (`pane-444`)
        let sub = resolve_target(&doc, "sub-backend-1").unwrap();
        assert_eq!(sub.seat_id, "pane-444");
    }

    #[test]
    fn alt_screen_chrome_stripping_logical_unwrapping_and_sync_pane_run_wait_ms() {
        // 1) TUI chrome stripping + logical line unwrapping
        let raw_alt = vec![
            "────────────────────────────────────────".to_string(),
            "│ Building the distributed ticket engine and validating all HMAC webhook signatures".to_string(),
            "│ across multiple lanes with zero dropped messages. │".to_string(),
            "│ Building the distributed ticket engine and validating all HMAC webhook signatures".to_string(),
            "│ - step 1: verified".to_string(),
            "│ Status: green".to_string(),
            "  shift+tab agents · ctrl+p commands  ".to_string(),
            "╭──────────────────────────────────────╮".to_string(),
        ];
        let stripped = strip_tui_chrome_lines(raw_alt);
        assert!(stripped.iter().all(|l| !l.contains("ctrl+p commands")));
        assert!(stripped.iter().all(|l| !l.starts_with('─') && !l.starts_with('╭')));
        let logical = unwrap_alt_screen_lines(stripped);
        assert!(
            logical.iter().any(|l| l.contains("HMAC webhook signatures across multiple lanes")),
            "expected hard-wrapped prose to stitch cleanly: {logical:?}"
        );
        assert!(logical.iter().any(|l| l == "- step 1: verified"));
        assert!(logical.iter().any(|l| l == "Status: green"));

        // 2) Synchronous `run_command_with_wait` captures stdout and exact exit code on a live shell PTY
        let tmp = std::env::temp_dir().join(format!(
            "lattice_sync_run_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = tmp.join("data");
        let run_dir = tmp.join("run");
        let _ = fs::create_dir_all(&data_dir);
        let _ = fs::create_dir_all(&run_dir);
        let pty = PtyManager::new();
        let opened = open_workspace(&data_dir, &run_dir, &pty, "sync-test", "/tmp");
        let seat = opened["seat_id"].as_str().unwrap().to_string();
        std::thread::sleep(std::time::Duration::from_millis(120));

        let ok_res =
            run_command_with_wait(&data_dir, &pty, &seat, "echo SYNC_RUN_OK_42", 5000).unwrap();
        assert_eq!(ok_res["ok"].as_bool(), Some(true), "ok_res={ok_res}");
        assert_eq!(ok_res["completed"].as_bool(), Some(true));
        assert_eq!(ok_res["exit_code"].as_i64(), Some(0));
        assert!(
            ok_res["output"].as_str().unwrap_or("").contains("SYNC_RUN_OK_42"),
            "output={ok_res}"
        );

        let err_res = run_command_with_wait(
            &data_dir,
            &pty,
            &seat,
            "echo FAIL_MARKER_7; (exit 7)",
            5000,
        )
        .unwrap();
        assert_eq!(err_res["ok"].as_bool(), Some(false), "err_res={err_res}");
        assert_eq!(err_res["completed"].as_bool(), Some(true));
        assert_eq!(err_res["exit_code"].as_i64(), Some(7));
        assert!(
            err_res["output"].as_str().unwrap_or("").contains("FAIL_MARKER_7"),
            "output={err_res}"
        );

        pty.kill_all();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn default_shell_args_uses_login_flag_only_for_macos_bare_shells() {
        assert_eq!(default_shell_args("zsh", &[], true), vec!["-l"]);
        assert_eq!(default_shell_args("/bin/zsh", &[], true), vec!["-l"]);
        assert_eq!(default_shell_args("/opt/homebrew/bin/bash", &[], true), vec!["-l"]);
        assert_eq!(default_shell_args("fish", &[], true), vec!["-l"]);
        assert_eq!(
            default_shell_args("zsh", &["-c".to_string(), "echo hi".to_string()], true),
            vec!["-c", "echo hi"]
        );
        assert!(default_shell_args("codex", &[], true).is_empty());
        assert!(default_shell_args("sh", &[], true).is_empty());
        assert!(default_shell_args("zsh", &[], false).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn build_augmented_unix_path_includes_homebrew_and_existing_user_toolchains() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice-path-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let npm_bin = tmp.join(".npm-global/bin");
        let nvm_v20 = tmp.join(".nvm/versions/node/v20.11.0/bin");
        let nvm_v22 = tmp.join(".nvm/versions/node/v22.5.0/bin");
        let fnm_mac = tmp.join("Library/Application Support/fnm/aliases/default/bin");
        fs::create_dir_all(&npm_bin).unwrap();
        fs::create_dir_all(&nvm_v20).unwrap();
        fs::create_dir_all(&nvm_v22).unwrap();
        fs::create_dir_all(&fnm_mac).unwrap();

        let mac_path = build_augmented_unix_path("/usr/bin:/bin", Some(&tmp.display().to_string()), true);
        let mac_parts: Vec<&str> = mac_path.split(':').collect();
        assert_eq!(mac_parts[0], format!("{}/.local/bin", tmp.display()));
        assert!(mac_parts.contains(&"/opt/homebrew/bin"));
        assert!(mac_parts.contains(&"/opt/homebrew/sbin"));
        assert!(mac_parts.contains(&"/usr/local/bin"));
        assert!(mac_parts.contains(&npm_bin.to_str().unwrap()));
        assert!(mac_parts.contains(&nvm_v22.to_str().unwrap()));
        assert!(mac_parts.contains(&fnm_mac.to_str().unwrap()));

        let linux_path = build_augmented_unix_path("/usr/bin:/bin", Some(&tmp.display().to_string()), false);
        let linux_parts: Vec<&str> = linux_path.split(':').collect();
        assert!(!linux_parts.contains(&"/opt/homebrew/bin"));
        assert!(linux_parts.contains(&npm_bin.to_str().unwrap()));

        let _ = fs::remove_dir_all(&tmp);
    }
}
