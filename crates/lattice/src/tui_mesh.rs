use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use lattice_core::terminal::{ScreenSnapshot, TerminalCell, TerminalColor};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(not(unix))]
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};

use crate::tui::{
    AgentState, MachineInfo, PaneView, PtyInbound, SessionView, TabView, WorkspaceView,
    canonical_agent_kind, is_known_agent_program,
};

/// Composite key uniquely identifying any pane across all connected machines.
/// Format: `"{machine_id}::{seat_id}"` (e.g. `"local::pane-2"` or `"tc1::pane-1"`).
pub fn pane_key(machine_id: &str, seat_id: &str) -> String {
    format!("{machine_id}::{seat_id}")
}

/// Split a composite pane key back into `(machine_id, seat_id)`.
pub fn split_pane_key(key: &str) -> (&str, &str) {
    key.split_once("::").unwrap_or(("local", key))
}

const CROCKFORD32: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Deterministic 4-char Crockford Base32 immutable machine code (`m<id>`, e.g. `m7k2`),
/// bit-identical to `web/mesh.mjs` `machineCodeFor(seed)`.
pub fn machine_code_for(seed: &str) -> String {
    let raw = seed.trim();
    if raw.is_empty() {
        return "m0000".to_string();
    }
    let h = lattice_core::sha256::sha256(raw.as_bytes());
    let bits = ((h[0] as u32) << 12) | ((h[1] as u32) << 4) | ((h[2] as u32) >> 4);
    let mut out = String::with_capacity(5);
    out.push('m');
    for shift in [15, 10, 5, 0] {
        out.push(CROCKFORD32[((bits >> shift) & 31) as usize] as char);
    }
    out
}

/// Clean short machine slug (`"ai-server"`, `"laptop"`, `"gpu-01"`, etc.).
pub fn slugify_machine(raw: &str) -> String {
    let s: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "local".to_string()
    } else {
        trimmed
    }
}

#[cfg(unix)]
struct BusConn {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
}

#[cfg(not(unix))]
struct BusConn {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    next_id: u64,
}

/// Lightweight persistent `bus.sock` (Unix) / loopback `bus_port` (Windows) client with
/// automatic same-user peer verification on Unix and transparent 1-retry reconnect on stale EOF.
pub struct BusClient {
    sock_path: PathBuf,
    conn: Option<BusConn>,
}

impl BusClient {
    pub fn new(runtime_dir: &Path) -> Self {
        Self {
            sock_path: runtime_dir.join("bus.sock"),
            conn: None,
        }
    }

    #[cfg(unix)]
    async fn connect_verified(sock_path: &Path, timeout: Duration) -> Result<BusConn, String> {
        let connect_timeout = timeout.min(Duration::from_millis(400));
        let stream = tokio::time::timeout(connect_timeout, UnixStream::connect(sock_path))
            .await
            .map_err(|_| "bus.sock connect timeout".to_string())?
            .map_err(|e| format!("bus.sock connect failed: {e}"))?;
        lattice_ipc::verify_same_user_peer(&stream)
            .map_err(|e| format!("bus.sock peer verification failed: {e}"))?;
        let (rd, wr) = stream.into_split();
        Ok(BusConn {
            reader: BufReader::new(rd),
            writer: wr,
            next_id: 1,
        })
    }

    #[cfg(not(unix))]
    async fn connect_verified(sock_path: &Path, timeout: Duration) -> Result<BusConn, String> {
        let runtime_dir = sock_path.parent().unwrap_or_else(|| Path::new("."));
        let ep = lattice_ipc::load_local_endpoints(runtime_dir)
            .filter(|e| e.bus_port > 0)
            .ok_or_else(|| "bus endpoint unavailable (endpoints.json missing bus_port)".to_string())?;
        let connect_timeout = timeout.min(Duration::from_millis(400));
        let stream = tokio::time::timeout(
            connect_timeout,
            TcpStream::connect(("127.0.0.1", ep.bus_port)),
        )
        .await
        .map_err(|_| "bus connect timeout".to_string())?
        .map_err(|e| format!("bus connect failed: {e}"))?;
        let _ = stream.set_nodelay(true);
        let (rd, wr) = stream.into_split();
        Ok(BusConn {
            reader: BufReader::new(rd),
            writer: wr,
            next_id: 1,
        })
    }

    async fn exchange(
        conn: &mut BusConn,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Result<Value, String>, String> {
        let id = conn.next_id;
        conn.next_id = conn.next_id.wrapping_add(1);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line_out = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        line_out.push('\n');

        let io_res = tokio::time::timeout(timeout, async {
            conn.writer.write_all(line_out.as_bytes()).await?;
            conn.writer.flush().await?;
            let mut raw_buf = Vec::new();
            let n = (&mut conn.reader)
                .take(lattice_ipc::MAX_JSONRPC_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut raw_buf)
                .await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("bus.sock EOF: {method}"),
                ));
            }
            if raw_buf.len() > lattice_ipc::MAX_JSONRPC_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("bus.sock response exceeded max line size: {method}"),
                ));
            }
            String::from_utf8(raw_buf)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })
        .await;

        let line = match io_res {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => return Err(format!("bus.sock io failed: {e}")),
            Err(_) => return Err(format!("bus.sock timeout: {method}")),
        };

        let val: Value =
            serde_json::from_str(&line).map_err(|e| format!("bus.sock invalid json: {e}"))?;
        if let Some(err) = val.get("error") {
            let msg = err["message"]
                .as_str()
                .unwrap_or("bus.sock rpc error")
                .to_string();
            return Ok(Err(msg));
        }
        Ok(Ok(val.get("result").cloned().unwrap_or(Value::Null)))
    }

    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        for attempt in 0..2 {
            let reused = self.conn.is_some();
            if self.conn.is_none() {
                self.conn = Some(Self::connect_verified(&self.sock_path, timeout).await?);
            }
            let conn = self.conn.as_mut().unwrap();
            match Self::exchange(conn, method, &params, timeout).await {
                Ok(rpc_res) => return rpc_res,
                Err(io_err) => {
                    self.conn = None;
                    if reused && attempt == 0 {
                        continue;
                    }
                    return Err(io_err);
                }
            }
        }
        Err(format!("bus.sock rpc failed: {method}"))
    }
}

const MAX_POOLED_BUS_CONNS_PER_DIR: usize = 8;
const MAX_POOLED_BUS_DIRS: usize = 8;
static BUS_CONN_POOL: OnceLock<Mutex<HashMap<PathBuf, Vec<BusConn>>>> = OnceLock::new();

fn pop_pooled_bus_conn(sock_path: &Path) -> Option<BusConn> {
    let pool = BUS_CONN_POOL.get()?;
    pool.lock().ok()?.get_mut(sock_path)?.pop()
}

fn push_pooled_bus_conn(sock_path: PathBuf, conn: BusConn) {
    let pool = BUS_CONN_POOL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = pool.lock() {
        if guard.len() >= MAX_POOLED_BUS_DIRS && !guard.contains_key(&sock_path) {
            guard.clear();
        }
        let list = guard.entry(sock_path).or_default();
        if list.len() < MAX_POOLED_BUS_CONNS_PER_DIR {
            list.push(conn);
        }
    }
}

/// Call any JSON-RPC method on Lattice's high-speed `bus.sock`.
/// Reuses verified persistent `UnixStream` connections from a bounded pool (with transparent
/// 1-retry reconnect on stale EOF) so concurrent `tokio::join!` / `JoinSet` calls run in
/// parallel without per-call connect/accept churn.
/// Supports `_machine` forwarding to ANY connected SSH, Tailcat, or mesh peer.
pub async fn bus_rpc_call(
    runtime_dir: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let sock = runtime_dir.join("bus.sock");
    for attempt in 0..2 {
        let pooled = if attempt == 0 {
            pop_pooled_bus_conn(&sock)
        } else {
            None
        };
        let reused = pooled.is_some();
        let mut conn = match pooled {
            Some(c) => c,
            None => BusClient::connect_verified(&sock, timeout).await?,
        };
        match BusClient::exchange(&mut conn, method, &params, timeout).await {
            Ok(rpc_res) => {
                push_pooled_bus_conn(sock, conn);
                return rpc_res;
            }
            Err(io_err) => {
                if reused && attempt == 0 {
                    continue;
                }
                return Err(io_err);
            }
        }
    }
    Err(format!("bus.sock rpc failed: {method}"))
}

/// Discover ALL machines reachable by this host (`local` + direct SSH/Tailcat tunnels + relayed mesh peers).
pub async fn fetch_all_machines(runtime_dir: &Path, local_hostname: &str) -> Option<Vec<MachineInfo>> {
    let (list_res, mesh_res) = tokio::join!(
        bus_rpc_call(runtime_dir, "machines.list", json!({}), Duration::from_millis(800)),
        bus_rpc_call(runtime_dir, "mesh.peers", json!({}), Duration::from_millis(800)),
    );

    let list_val = list_res.ok()?;
    let mesh_val = mesh_res.ok();

    let self_mesh_name = mesh_val
        .as_ref()
        .and_then(|v| v["self"]["name"].as_str())
        .map(slugify_machine)
        .unwrap_or_else(|| slugify_machine(local_hostname));

    // Index mesh peer info by id / name / label for richer naming + relayed peer discovery
    let mut mesh_by_id: HashMap<String, Value> = HashMap::new();
    let mut relayed_peers: Vec<Value> = Vec::new();
    if let Some(arr) = mesh_val.as_ref().and_then(|v| v["machines"].as_array()) {
        for entry in arr {
            if entry["kind"].as_str() == Some("self") {
                continue;
            }
            if let Some(tid) = entry["tunnel_id"].as_str() {
                mesh_by_id.insert(tid.to_string(), entry.clone());
            } else if entry["kind"].as_str() == Some("relay") {
                relayed_peers.push(entry.clone());
            }
        }
    }

    let mut out = Vec::new();
    let mut idx = 1usize;

    // 1. Always put local machine first (with immutable `m<id>` code)
    let loc = list_val.get("local");
    let local_label = loc
        .and_then(|l| l["label"].as_str())
        .unwrap_or("This computer")
        .to_string();
    let local_code = loc
        .and_then(|l| l["code"].as_str())
        .or_else(|| mesh_val.as_ref().and_then(|v| v["self"]["code"].as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| {
            let seed = loc
                .and_then(|l| l["machine_id"].as_str())
                .or_else(|| mesh_val.as_ref().and_then(|v| v["self"]["machine_id"].as_str()))
                .unwrap_or(&self_mesh_name);
            machine_code_for(seed)
        });
    out.push(MachineInfo {
        id: "local".to_string(),
        code: local_code,
        index: idx,
        slug: self_mesh_name,
        label: local_label,
        mode: "local".to_string(),
        status: loc
            .and_then(|l| l["status"].as_str())
            .unwrap_or("connected")
            .to_string(),
        latency_ms: loc.and_then(|l| l["latency_ms"].as_u64()),
        is_local: true,
    });
    idx += 1;

    // 2. Direct SSH / Tailcat tunnels
    if let Some(arr) = list_val["machines"].as_array() {
        for m in arr {
            let Some(id) = m["id"].as_str() else { continue };
            let label = m["label"].as_str().unwrap_or(id).to_string();
            let mesh_name = m["mesh_identity"]["name"]
                .as_str()
                .or_else(|| mesh_by_id.get(id).and_then(|e| e["name"].as_str()))
                .map(slugify_machine)
                .unwrap_or_else(|| slugify_machine(&label));
            let code = m["code"]
                .as_str()
                .or_else(|| m["mesh_identity"]["code"].as_str())
                .or_else(|| mesh_by_id.get(id).and_then(|e| e["code"].as_str()))
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let seed = m["mesh_identity"]["machine_id"]
                        .as_str()
                        .or_else(|| mesh_by_id.get(id).and_then(|e| e["machine_id"].as_str()))
                        .unwrap_or(id);
                    machine_code_for(seed)
                });
            out.push(MachineInfo {
                id: id.to_string(),
                code,
                index: idx,
                slug: mesh_name,
                label,
                mode: m["mode"].as_str().unwrap_or("ssh").to_string(),
                status: m["status"].as_str().unwrap_or("offline").to_string(),
                latency_ms: m["latency_ms"].as_u64(),
                is_local: false,
            });
            idx += 1;
        }
    }

    // 3. Relayed mesh peers (2-hop machines without a direct local tunnel)
    for rp in relayed_peers {
        let Some(name) = rp["name"].as_str() else { continue };
        let slug = slugify_machine(name);
        if out.iter().any(|m| m.slug == slug || m.id == name) {
            continue;
        }
        let label = rp["label"].as_str().unwrap_or(name).to_string();
        let code = rp["code"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| {
                let seed = rp["machine_id"].as_str().unwrap_or(name);
                machine_code_for(seed)
            });
        out.push(MachineInfo {
            id: name.to_string(),
            code,
            index: idx,
            slug,
            label,
            mode: "mesh".to_string(),
            status: "connected".to_string(),
            latency_ms: None,
            is_local: false,
        });
        idx += 1;
    }

    Some(out)
}

/// Parse a `session.get` result JSON into `(SessionView, per-pane agent map)`.
pub fn parse_session_and_agents(
    machine_id: &str,
    val: &Value,
) -> (SessionView, HashMap<String, (String, AgentState, String)>) {
    let mut workspaces = Vec::new();
    let mut agents = HashMap::new();

    if let Some(arr) = val["workspaces"].as_array() {
        for w in arr {
            let mut tabs = Vec::new();
            if let Some(tarr) = w["tabs"].as_array() {
                for t in tarr {
                    let mut panes = Vec::new();
                    if let Some(parr) = t["panes"].as_array() {
                        for p in parr {
                            let id = p["id"].as_str().unwrap_or("").to_string();
                            let seat_id = p["seat_id"].as_str().unwrap_or("").to_string();
                            let name = p["name"].as_str().unwrap_or("").to_string();
                            let cwd = p["cwd"].as_str().unwrap_or("").to_string();
                            let base_prog = p["program"].as_str().unwrap_or("sh");
                            let live_prog = p["live_program"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or(base_prog);

                            if is_known_agent_program(live_prog) && !seat_id.is_empty() {
                                let raw_state = p["agent_status"]["state"]
                                    .as_str()
                                    .unwrap_or("idle");
                                let st = AgentState::from_str(raw_state);
                                let effective_st = if st == AgentState::None {
                                    AgentState::Idle
                                } else {
                                    st
                                };
                                agents.insert(
                                    pane_key(machine_id, &seat_id),
                                    (
                                        canonical_agent_kind(live_prog).to_string(),
                                        effective_st,
                                        name.clone(),
                                    ),
                                );
                            }

                            panes.push(PaneView {
                                id,
                                seat_id,
                                name,
                                cwd,
                                program: live_prog.to_string(),
                            });
                        }
                    }
                    tabs.push(TabView {
                        id: t["id"].as_str().unwrap_or("").to_string(),
                        name: t["name"].as_str().unwrap_or("1").to_string(),
                        panes,
                        focused: t["focused"].as_u64().unwrap_or(0) as usize,
                    });
                }
            }
            workspaces.push(WorkspaceView {
                id: w["id"].as_str().unwrap_or("").to_string(),
                name: w["name"].as_str().unwrap_or("workspace").to_string(),
                cwd: w["cwd"].as_str().unwrap_or("").to_string(),
                tabs,
                active_tab: w["active_tab"].as_u64().unwrap_or(0) as usize,
            });
        }
    }

    let active_workspace = val["active_workspace"].as_u64().unwrap_or(0) as usize;
    (
        SessionView {
            workspaces,
            active_workspace,
        },
        agents,
    )
}

/// Fetch unified multi-machine sessions & live agent statuses via `bus.sock` concurrently.
pub async fn fetch_multi_machine_state(
    runtime_dir: &Path,
    machines: &[MachineInfo],
) -> (
    HashMap<String, SessionView>,
    HashMap<String, (String, AgentState, String)>,
) {
    let mut sessions = HashMap::new();
    let mut agents = HashMap::new();

    // Build slug / code -> machine_id lookup so `agent.list {mesh:true}` maps cleanly to our machine IDs
    let mut slug_to_id: HashMap<String, String> = HashMap::new();
    for m in machines {
        slug_to_id.insert(m.slug.clone(), m.id.clone());
        slug_to_id.insert(m.code.to_ascii_lowercase(), m.id.clone());
        slug_to_id.insert(m.id.to_ascii_lowercase(), m.id.clone());
        slug_to_id.insert(slugify_machine(&m.label), m.id.clone());
    }

    // 1. Spawn concurrent `session.get` for every connected machine + `agent.list {mesh:true, all:true}`
    let mut join_set = tokio::task::JoinSet::new();
    for m in machines {
        if m.status != "connected" && !m.is_local {
            continue;
        }
        let dir = runtime_dir.to_path_buf();
        let mid = m.id.clone();
        let is_local = m.is_local;
        join_set.spawn(async move {
            let params = if is_local {
                json!({})
            } else {
                json!({ "_machine": mid })
            };
            let timeout = if is_local {
                Duration::from_millis(900)
            } else {
                Duration::from_millis(2200)
            };
            let res = bus_rpc_call(&dir, "session.get", params, timeout).await;
            (mid, res)
        });
    }

    let agent_list_fut = bus_rpc_call(
        runtime_dir,
        "agent.list",
        json!({ "mesh": true, "include_shells": true }),
        Duration::from_millis(2200),
    );

    let (agent_res, sess_results) = tokio::join!(agent_list_fut, async {
        let mut out = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(item) = res {
                out.push(item);
            }
        }
        out
    });

    for (mid, res) in sess_results {
        if let Ok(val) = res {
            let (sv, pane_agents) = parse_session_and_agents(&mid, &val);
            if !sv.workspaces.is_empty() {
                sessions.insert(mid, sv);
            }
            agents.extend(pane_agents);
        }
    }

    // 2. Overlay authoritative live states from `agent.list {mesh:true, all:true}`
    if let Ok(val) = agent_res {
        let items = val["panes"]
            .as_array()
            .or_else(|| val["agents"].as_array());
        if let Some(arr) = items {
            for ag in arr {
                let Some(seat_id) = ag["seat_id"].as_str() else {
                    continue;
                };
                let is_agent = ag["is_agent"].as_bool().unwrap_or(false);
                let prog = ag["harness"]
                    .as_str()
                    .or_else(|| ag["live_program"].as_str())
                    .unwrap_or("sh");
                if !is_agent && !is_known_agent_program(prog) {
                    continue;
                }
                let raw_mach = ag["machine"].as_str().unwrap_or("local");
                let mid = slug_to_id
                    .get(&slugify_machine(raw_mach))
                    .or_else(|| slug_to_id.get(&raw_mach.to_ascii_lowercase()))
                    .cloned()
                    .unwrap_or_else(|| "local".to_string());
                let state = AgentState::from_str(ag["state"].as_str().unwrap_or("idle"));
                let effective = if state == AgentState::None {
                    AgentState::Idle
                } else {
                    state
                };
                let name = ag["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| ag["display_name"].as_str())
                    .unwrap_or("")
                    .to_string();
                agents.insert(
                    pane_key(&mid, seat_id),
                    (canonical_agent_kind(prog).to_string(), effective, name),
                );
            }
        }
    }

    (sessions, agents)
}

/// Convert plain screen lines returned by remote `session.pane.read` into a `ScreenSnapshot`.
pub fn lines_to_snapshot(lines: &[String], cols: u16, rows: u16) -> ScreenSnapshot {
    let cols = cols.max(20);
    let rows = rows.max(4);
    let mut grid = Vec::with_capacity(rows as usize);
    let mut cursor_y = 0u16;
    let mut cursor_x = 0u16;

    // Show the bottom `rows` lines if more lines were returned
    let start = lines.len().saturating_sub(rows as usize);
    let visible = &lines[start..];

    for (ri, line) in visible.iter().enumerate() {
        let mut row = Vec::with_capacity(cols as usize);
        let mut col_idx = 0usize;
        for ch in line.chars() {
            if col_idx >= cols as usize {
                break;
            }
            row.push(TerminalCell {
                text: ch.to_string(),
                fg: TerminalColor::Default,
                bg: TerminalColor::Default,
                bold: false,
                italic: false,
                underline: false,
                inverse: false,
            });
            col_idx += 1;
        }
        if !line.trim_end().is_empty() {
            cursor_y = ri as u16;
            cursor_x = (col_idx as u16).min(cols.saturating_sub(1));
        }
        while row.len() < cols as usize {
            row.push(TerminalCell {
                text: " ".to_string(),
                fg: TerminalColor::Default,
                bg: TerminalColor::Default,
                bold: false,
                italic: false,
                underline: false,
                inverse: false,
            });
        }
        grid.push(row);
    }

    while grid.len() < rows as usize {
        let mut row = Vec::with_capacity(cols as usize);
        for _ in 0..cols {
            row.push(TerminalCell {
                text: " ".to_string(),
                fg: TerminalColor::Default,
                bg: TerminalColor::Default,
                bold: false,
                italic: false,
                underline: false,
                inverse: false,
            });
        }
        grid.push(row);
    }

    ScreenSnapshot {
        cols,
        rows,
        cursor_x,
        cursor_y,
        grid,
    }
}

/// Spawn an adaptive non-blocking remote PTY worker over `bus.sock` for a peered machine pane.
/// Handles input forwarding, resizing, and flicker-free screen updates.
pub fn spawn_remote_pane_worker(
    runtime_dir: PathBuf,
    machine_id: String,
    seat_id: String,
    initial_size: (u16, u16),
    pty_tx: mpsc::UnboundedSender<PtyInbound>,
) -> (
    mpsc::UnboundedSender<Vec<u8>>,
    mpsc::UnboundedSender<(u16, u16)>,
    mpsc::UnboundedSender<(i32, u16, u16)>,
    tokio::task::AbortHandle,
) {
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (resize_tx, mut resize_rx) = mpsc::unbounded_channel::<(u16, u16)>();
    let (scroll_tx, mut scroll_rx) = mpsc::unbounded_channel::<(i32, u16, u16)>();

    let key = pane_key(&machine_id, &seat_id);

    let handle = tokio::spawn(async move {
        let mut bus = BusClient::new(&runtime_dir);
        let mut cur_size = (initial_size.0.max(20), initial_size.1.max(4));
        let mut last_lines: Vec<String> = Vec::new();
        let mut last_activity = Instant::now();
        let wake = std::sync::Arc::new(Notify::new());

        // Best-effort initial resize on remote pane
        let _ = bus
            .call(
                "session.pane.resize",
                json!({
                    "_machine": machine_id,
                    "target": seat_id,
                    "cols": cur_size.0,
                    "rows": cur_size.1,
                }),
                Duration::from_millis(1200),
            )
            .await;

        let _ = pty_tx.send(PtyInbound::Status {
            seat_id: key.clone(),
            alive: true,
        });

        let mut first_poll = true;
        loop {
            // Adaptive cadence: instant on first poll or after input, 160ms while active, 550ms when idle
            if !first_poll {
                let cadence = if last_activity.elapsed() < Duration::from_secs(3) {
                    Duration::from_millis(160)
                } else {
                    Duration::from_millis(550)
                };
                tokio::select! {
                    biased;
                    Some(bytes) = input_rx.recv() => {
                        let mut buf = bytes;
                        while let Ok(more) = input_rx.try_recv() {
                            buf.extend_from_slice(&more);
                        }
                        let text = String::from_utf8_lossy(&buf).to_string();
                        let _ = bus.call(
                            "session.pane.send_text",
                            json!({
                                "_machine": machine_id,
                                "target": seat_id,
                                "text": text,
                                "enter": false,
                            }),
                            Duration::from_millis(2000),
                        ).await;
                        last_activity = Instant::now();
                        // Tiny settle before reading updated prompt/output
                        tokio::time::sleep(Duration::from_millis(35)).await;
                    }
                    Some((c, r)) = resize_rx.recv() => {
                        let mut latest = (c.max(20), r.max(4));
                        while let Ok((nc, nr)) = resize_rx.try_recv() {
                            latest = (nc.max(20), nr.max(4));
                        }
                        if latest != cur_size {
                            cur_size = latest;
                            let _ = bus.call(
                                "session.pane.resize",
                                json!({
                                    "_machine": machine_id,
                                    "target": seat_id,
                                    "cols": cur_size.0,
                                    "rows": cur_size.1,
                                }),
                                Duration::from_millis(1500),
                            ).await;
                        }
                    }
                    Some(_scroll) = scroll_rx.recv() => {
                        // Drain scroll events
                        while scroll_rx.try_recv().is_ok() {}
                    }
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(cadence) => {}
                }
            }
            first_poll = false;

            // Drain any pending input before polling screen
            let mut pending_input = Vec::new();
            while let Ok(b) = input_rx.try_recv() {
                pending_input.extend_from_slice(&b);
            }
            if !pending_input.is_empty() {
                let text = String::from_utf8_lossy(&pending_input).to_string();
                let _ = bus
                    .call(
                        "session.pane.send_text",
                        json!({
                            "_machine": machine_id,
                            "target": seat_id,
                            "text": text,
                            "enter": false,
                        }),
                        Duration::from_millis(2000),
                    )
                    .await;
                last_activity = Instant::now();
            }

            // Poll remote screen lines over persistent bus.sock connection
            match bus
                .call(
                    "session.pane.read",
                    json!({
                        "_machine": machine_id,
                        "target": seat_id,
                        "lines": cur_size.1.max(24),
                    }),
                    Duration::from_millis(2200),
                )
                .await
            {
                Ok(val) => {
                    let lines: Vec<String> = val["lines"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .map(|v| v.as_str().unwrap_or("").to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    if lines != last_lines || last_lines.is_empty() {
                        if lines != last_lines {
                            last_activity = Instant::now();
                        }
                        last_lines = lines.clone();
                        let snap = lines_to_snapshot(&lines, cur_size.0, cur_size.1);
                        if pty_tx
                            .send(PtyInbound::Snapshot {
                                seat_id: key.clone(),
                                snap,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(_) => {
                    // Never blank existing snapshot on transient network hiccup!
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            }
        }
    });

    (input_tx, resize_tx, scroll_tx, handle.abort_handle())
}
