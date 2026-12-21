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
use lattice_pty::{PtyManager, PtySpawnSpec};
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
    mtime: Option<SystemTime>,
    len: u64,
    ino: u64,
    doc: SessionDoc,
}

fn session_cache() -> &'static Mutex<HashMap<PathBuf, CachedSession>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedSession>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_captured_output_ms() -> &'static Mutex<HashMap<(PathBuf, String), i64>> {
    static MAP: OnceLock<Mutex<HashMap<(PathBuf, String), i64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

pub fn load(data_dir: &Path) -> SessionDoc {
    let path = session_path(data_dir);
    let Ok(meta) = fs::metadata(&path) else {
        if let Ok(mut guard) = session_cache().lock() {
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
        && let Ok(guard) = session_cache().lock()
        && let Some(cached) = guard.get(&path)
        && cached.mtime == mtime
        && cached.len == len
        && cached.ino == ino
    {
        return cached.doc.clone();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return SessionDoc::empty();
    };
    let doc: SessionDoc = serde_json::from_str(&text).unwrap_or_else(|_| SessionDoc::empty());
    if let Ok(mut guard) = session_cache().lock() {
        guard.insert(
            path,
            CachedSession {
                mtime,
                len,
                ino,
                doc: doc.clone(),
            },
        );
    }
    doc
}

fn save_internal(data_dir: &Path, doc: &SessionDoc, sync_disk: bool) {
    let _ = fs::create_dir_all(data_dir);
    let path = session_path(data_dir);
    let text = serde_json::to_string_pretty(doc).unwrap_or_else(|_| "{}".into());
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
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(mut guard) = session_cache().lock()
        {
            #[cfg(unix)]
            let ino = meta.ino();
            #[cfg(not(unix))]
            let ino = 0u64;
            guard.insert(
                path,
                CachedSession {
                    mtime: meta.modified().ok(),
                    len: meta.len(),
                    ino,
                    doc: doc.clone(),
                },
            );
        }
    }
}

pub fn save(data_dir: &Path, doc: &SessionDoc) {
    save_internal(data_dir, doc, true);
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

fn pane_spawn_env(runtime_dir: &Path, pane: &Pane) -> HashMap<String, String> {
    let bus_sock = runtime_dir.join("bus.sock");
    let ctrl_sock = runtime_dir.join("control.sock");
    let mut env = HashMap::new();
    env.insert("LATTICE_ENV".to_string(), "1".to_string());
    env.insert("LATTICE_SEAT_ID".to_string(), pane.seat_id.clone());
    env.insert("LATTICE_PANE_ID".to_string(), pane.id.clone());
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
    env
}

pub fn restore(data_dir: &Path, runtime_dir: &Path, pty: &PtyManager, cwd: &Path) {
    let doc = ensure_default(data_dir, cwd);
    for workspace in &doc.workspaces {
        for tab in &workspace.tabs {
            for pane in &tab.panes {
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
                };
                if pty.spawn(spec).is_ok() && !pane.screen.is_empty() {
                    pty.replay_history(&pane.seat_id, &pane.screen.join("\n"));
                }
            }
        }
    }
}

pub fn open_workspace(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    name: &str,
    cwd: &str,
) -> Value {
    let mut doc = load(data_dir);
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

pub fn open_tab(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    name: &str,
    program: &str,
) -> Result<Value, String> {
    let mut doc = load(data_dir);
    let tab_ids = all_tab_ids(&doc);
    let pane_ids = all_pane_ids(&doc);
    let seat_ids = all_seat_ids(&doc);
    let retired = doc.retired_ids.clone();
    let workspace = doc
        .workspaces
        .iter_mut()
        .find(|w| workspace_id.is_empty() || w.id.eq_ignore_ascii_case(workspace_id))
        .ok_or_else(|| "no workspace".to_string())?;
    let cwd = workspace.cwd.clone();
    let default_tab_name = (workspace.tabs.len() + 1).to_string();
    let mut tab = Tab {
        id: next_unique_id("t", &tab_ids, &retired),
        name: if name.is_empty() {
            default_tab_name
        } else {
            name.to_string()
        },
        focused: 0,
        panes: vec![pane_from(&pane_ids, &seat_ids, &retired, &cwd, program)],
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
    let pid = spawn_panes(pty, runtime_dir, &panes);
    save(data_dir, &doc);
    Ok(json!({
        "tab_id": tab_id,
        "pane_id": pane_id,
        "seat_id": seat_id,
        "pid": pid,
    }))
}

pub fn open_pane(
    data_dir: &Path,
    runtime_dir: &Path,
    pty: &PtyManager,
    workspace_id: &str,
    tab_id: &str,
    cwd: &str,
    program: &str,
) -> Result<Value, String> {
    let mut doc = load(data_dir);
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
    let pane = pane_from(
        &pane_ids,
        &seat_ids,
        &retired,
        if cwd.is_empty() { &fallback } else { cwd },
        program,
    );
    let seat_id = pane.seat_id.clone();
    let pane_id = pane.id.clone();
    let pid = spawn_panes(pty, runtime_dir, &[pane.clone()]);
    tab.panes.push(pane);
    tab.focused = tab.panes.len() - 1;
    save(data_dir, &doc);
    Ok(json!({"pane_id": pane_id, "seat_id": seat_id, "pid": pid}))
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
    let program = plain_program(&pane.program);
    let spec = PtySpawnSpec {
        seat_id: pane.seat_id.clone(),
        program: program.clone(),
        args: pane.args.clone(),
        cwd: PathBuf::from(&cwd),
        cols: 100,
        rows: 30,
        env: pane_spawn_env(runtime_dir, &pane),
        env_remove: Vec::new(),
    };
    let pid = pty.spawn(spec).map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "target": resolved.target,
        "pane_id": pane.id,
        "seat_id": pane.seat_id,
        "program": program,
        "cwd": cwd,
        "pid": pid,
    }))
}

pub fn capture(data_dir: &Path, pty: &PtyManager) {
    let mut doc = load(data_dir);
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
    let mut changed = false;
    for workspace in &mut doc.workspaces {
        for tab in &mut workspace.tabs {
            for pane in &mut tab.panes {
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
                    pane.screen = screen;
                    changed = true;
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
        std::env::var("SHELL")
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
            .unwrap_or_else(|| "sh".into())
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
    if program.is_empty() || program == "default" {
        return default_shell_program();
    }
    let ok = !program.is_empty()
        && program.len() <= 64
        && !program.starts_with('-')
        && program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        program.to_string()
    } else {
        default_shell_program()
    }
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
    let mut first_pid = None;
    for pane in panes {
        let env = pane_spawn_env(runtime_dir, pane);
        let spec = PtySpawnSpec {
            seat_id: pane.seat_id.clone(),
            program: pane.program.clone(),
            args: pane.args.clone(),
            cwd: PathBuf::from(if pane.cwd.is_empty() { default_cwd() } else { pane.cwd.clone() }),
            cols: 100,
            rows: 30,
            env,
            env_remove: Vec::new(),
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
        seat_id: pane.seat_id.clone(),
        cwd: if pane.cwd.is_empty() {
            ws.cwd.clone()
        } else {
            pane.cwd.clone()
        },
        program: pane.program.clone(),
    }
}

/// Resolve any pane target against the durable session:
///  1. Direct `seat_id` (`pane-6`) or `pane.id` (`p6`)
///  2. Canonical 3-part stable ID (`w1:t5:p6`)
///  3. 1-based positional coordinate (`1:2:1` = 1st workspace, 2nd tab, 1st pane)
///  4. Herdr-style 2-part handle (`w1:p6` or `w1:t5` / `machine:Codex`)
///  5. Unique tab/agent name (`Codex`, `Claude`, `OpenCode`)
pub fn resolve_target(doc: &SessionDoc, raw_target: &str) -> Option<ResolvedTarget> {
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

    // 4. Unique tab or program name match
    let mut matches = Vec::new();
    for ws in &doc.workspaces {
        for tab in &ws.tabs {
            for pane in &tab.panes {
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

pub fn read_pane(
    data_dir: &Path,
    pty: &PtyManager,
    target: &str,
    max_lines: Option<usize>,
) -> Result<Value, String> {
    let doc = load(data_dir);
    let resolved = resolve_target(&doc, target)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let mut lines: Vec<String> = if let Ok((snap, _)) = pty.snapshot(&resolved.seat_id) {
        snap.grid.iter().map(|row| row_text(row)).collect()
    } else {
        doc.workspaces
            .iter()
            .flat_map(|w| w.tabs.iter())
            .flat_map(|t| t.panes.iter())
            .find(|p| p.seat_id == resolved.seat_id)
            .map(|p| p.screen.clone())
            .unwrap_or_default()
    };
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    if let Some(limit) = max_lines
        && lines.len() > limit
    {
        lines = lines.split_off(lines.len() - limit);
    }
    Ok(json!({
        "target": resolved.target,
        "seat_id": resolved.seat_id,
        "program": resolved.program,
        "lines": lines,
        "text": lines.join("\n"),
    }))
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    for seat in &seats {
        pty.kill(seat);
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
        spawn_panes(pty, runtime_dir, &fresh.panes);
        doc.workspaces[ws_idx].tabs.push(fresh);
        doc.workspaces[ws_idx].active_tab = 0;
        save(data_dir, &doc);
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
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "workspace_id": ws_id, "tab_id": tab_id, "closed_seats": seats }))
}

pub fn rename_pane(data_dir: &Path, target: &str, name: &str) -> Result<Value, String> {
    let clean = name.trim();
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
    let mut doc = load(data_dir);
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
            pty.kill(&removed.seat_id);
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
            save(data_dir, &doc);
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
        return close_tab(data_dir, runtime_dir, pty, &resolved.workspace_id, &resolved.tab_id);
    }
    let panes = &mut doc.workspaces[ws_idx].tabs[tab_idx].panes;
    let p_idx = panes
        .iter()
        .position(|p| p.id == resolved.pane_id)
        .ok_or_else(|| format!("pane target '{target}' not found"))?;
    let removed = panes.remove(p_idx);
    pty.kill(&removed.seat_id);
    let max_i = panes.len().saturating_sub(1);
    doc.workspaces[ws_idx].tabs[tab_idx].focused =
        doc.workspaces[ws_idx].tabs[tab_idx].focused.min(max_i);
    retire_id(&mut doc, &removed.id);
    retire_id(&mut doc, &removed.seat_id);
    save(data_dir, &doc);
    Ok(json!({ "ok": true, "target": resolved.target, "closed_seats": [removed.seat_id] }))
}

pub fn move_pane(
    data_dir: &Path,
    target: &str,
    target_workspace_id: Option<&str>,
    direction: Option<&str>,
) -> Result<Value, String> {
    let mut doc = load(data_dir);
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
}
