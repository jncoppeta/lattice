use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use lattice_core::terminal::{
    ScreenSnapshot, TerminalCell, TerminalColor, TerminalEmulator,
};
use lattice_ipc::ScreenDiffPacket;
use lattice_pty::{AlacrittyEmulator, ScrollOutcome};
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

/// Concurrently fetches live active Seat Agents (`seat.list`, `include_inactive: false`)
/// across local + all connected remote peer machines so background Seat Agents appear
/// in the TUI `agents` tray while running and disappear immediately upon auto-shutdown.
pub async fn fetch_active_seats_all_machines(
    runtime_dir: &Path,
    machines: &[MachineInfo],
) -> Vec<crate::tui::LiveSeatInfo> {
    let mut join_set = tokio::task::JoinSet::new();
    for m in machines {
        if m.status != "connected" && !m.is_local {
            continue;
        }
        let dir = runtime_dir.to_path_buf();
        let mid = m.id.clone();
        let mcode = m.code.clone();
        let is_local = m.is_local;
        join_set.spawn(async move {
            let params = if is_local {
                json!({ "include_inactive": false })
            } else {
                json!({ "_machine": mid, "include_inactive": false })
            };
            let timeout = if is_local {
                Duration::from_millis(600)
            } else {
                Duration::from_millis(1800)
            };
            let res = bus_rpc_call(&dir, "seat.list", params, timeout).await;
            (mid, mcode, res)
        });
    }

    let mut out = Vec::new();
    while let Some(item) = join_set.join_next().await {
        let Ok((mid, mcode, Ok(val))) = item else {
            continue;
        };
        let Some(arr) = val["seats"].as_array() else {
            continue;
        };
        for s in arr {
            let active = s["active"].as_bool().unwrap_or(false);
            let status = s["status"].as_str().unwrap_or("").to_ascii_lowercase();
            if !active || !matches!(status.as_str(), "running" | "active" | "starting") {
                continue;
            }
            let Some(seat_id) = s["seat_id"].as_str().filter(|v| !v.is_empty()) else {
                continue;
            };
            let role = s["role"].as_str().unwrap_or("seat").to_string();
            let harness = s["harness"]
                .as_str()
                .or_else(|| s["current_harness"].as_str())
                .unwrap_or("seat")
                .to_string();
            out.push(crate::tui::LiveSeatInfo {
                machine_id: mid.clone(),
                machine_code: mcode.clone(),
                seat_id: seat_id.to_string(),
                role,
                harness,
                status,
            });
        }
    }
    out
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

/// Minimal RFC-6455 masked client WebSocket frame writer (client -> server MUST be masked).
async fn ws_write_client_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = Vec::with_capacity(14 + payload.len());
    hdr.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len <= 125 {
        hdr.push(0x80 | (len as u8));
    } else if len <= 65535 {
        hdr.push(0x80 | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(0x80 | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    // Simple non-zero 4-byte mask derived from monotonic nanos
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u32)
        .unwrap_or(0x5a3c_91e7);
    let mask = nanos.to_be_bytes();
    hdr.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        hdr.push(b ^ mask[i & 3]);
    }
    writer.write_all(&hdr).await?;
    writer.flush().await
}

enum WsInbound {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Close,
}

/// Read one complete (possibly fragmented) RFC-6455 WebSocket message from server.
async fn ws_read_server_msg<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<WsInbound>> {
    let mut frag_opcode: Option<u8> = None;
    let mut frag_buf: Vec<u8> = Vec::new();
    loop {
        let mut h2 = [0u8; 2];
        match reader.read_exact(&mut h2).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let fin = (h2[0] & 0x80) != 0;
        let opcode = h2[0] & 0x0f;
        let masked = (h2[1] & 0x80) != 0;
        let mut len = (h2[1] & 0x7f) as u64;
        if len == 126 {
            let mut b2 = [0u8; 2];
            reader.read_exact(&mut b2).await?;
            len = u16::from_be_bytes(b2) as u64;
        } else if len == 127 {
            let mut b8 = [0u8; 8];
            reader.read_exact(&mut b8).await?;
            len = u64::from_be_bytes(b8);
        }
        if len > 16 * 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ws frame too large",
            ));
        }
        let mut mask_key = [0u8; 4];
        if masked {
            reader.read_exact(&mut mask_key).await?;
        }
        let mut payload = vec![0u8; len as usize];
        if len > 0 {
            reader.read_exact(&mut payload).await?;
        }
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask_key[i & 3];
            }
        }
        match opcode {
            0x8 => return Ok(Some(WsInbound::Close)),
            0x9 => return Ok(Some(WsInbound::Ping(payload))),
            0xA => continue, // Pong
            0x1 | 0x2 => {
                if fin {
                    return Ok(Some(if opcode == 0x1 {
                        WsInbound::Text(String::from_utf8_lossy(&payload).into_owned())
                    } else {
                        WsInbound::Binary(payload)
                    }));
                }
                frag_opcode = Some(opcode);
                frag_buf.clear();
                frag_buf.extend_from_slice(&payload);
            }
            0x0 => {
                if let Some(op) = frag_opcode {
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        let out = std::mem::take(&mut frag_buf);
                        return Ok(Some(if op == 0x1 {
                            WsInbound::Text(String::from_utf8_lossy(&out).into_owned())
                        } else {
                            WsInbound::Binary(out)
                        }));
                    }
                }
            }
            _ => {}
        }
    }
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Connect to local Lattice Web bridge (`web.sock` on Unix, or `127.0.0.1:<port>`) and perform
/// an HTTP/1.1 WebSocket Upgrade to `/api/machines/{machine_id}/ws/raw` for real-time full-color
/// remote PTY streaming (identical to the Web UI).
async fn connect_remote_pty_ws(
    runtime_dir: &Path,
    machine_id: &str,
    seat_id: &str,
    cols: u16,
    rows: u16,
) -> Result<
    (
        Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
        Vec<u8>,
    ),
    String,
> {
    let path = format!(
        "/api/machines/{}/ws/raw?seat_id={}&cols={}&rows={}&binary=1",
        percent_encode_query(machine_id),
        percent_encode_query(seat_id),
        cols.max(10),
        rows.max(4)
    );
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );

    async fn do_handshake<S>(
        mut stream: S,
        req: &str,
    ) -> Result<
        (
            Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
            Vec<u8>,
        ),
        String,
    >
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        tokio::time::timeout(Duration::from_millis(3500), async {
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| format!("ws handshake write: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("ws handshake flush: {e}"))?;

            let mut hdr = Vec::with_capacity(512);
            let mut tmp = [0u8; 512];
            let end_idx = loop {
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("ws handshake read: {e}"))?;
                if n == 0 {
                    return Err("ws handshake EOF".to_string());
                }
                hdr.extend_from_slice(&tmp[..n]);
                if let Some(pos) = hdr.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if hdr.len() > 8192 {
                    return Err("ws handshake header too large".to_string());
                }
            };
            let head_str = String::from_utf8_lossy(&hdr[..end_idx]);
            let first_line = head_str.lines().next().unwrap_or("");
            if !first_line.contains(" 101 ") {
                return Err(format!("ws upgrade rejected: {first_line}"));
            }
            let leftover = hdr[end_idx..].to_vec();
            let (r, w) = tokio::io::split(stream);
            Ok((
                Box::new(r) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                Box::new(w) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
                leftover,
            ))
        })
        .await
        .map_err(|_| "ws handshake timeout".to_string())?
    }

    #[cfg(unix)]
    {
        let web_sock = runtime_dir.join("web.sock");
        if web_sock.exists() {
            if let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_millis(800), UnixStream::connect(&web_sock))
                    .await
            {
                if lattice_ipc::verify_same_user_peer(&stream).is_ok() {
                    if let Ok(ok) = do_handshake(stream, &req).await {
                        return Ok(ok);
                    }
                }
            }
        }
    }

    let port: u16 = std::env::var("LATTICE_WEB_PORT")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(3478);
    let tcp = tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "tcp web connect timeout".to_string())?
    .map_err(|e| format!("tcp web connect failed: {e}"))?;
    let _ = tcp.set_nodelay(true);
    do_handshake(tcp, &req).await
}

/// Prefix an `AsyncRead` with any leftover bytes already read past the HTTP 101 header.
struct PrefixedReader {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
}

impl tokio::io::AsyncRead for PrefixedReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let data = self.prefix.get_ref();
        if pos < data.len() {
            let n = (data.len() - pos).min(buf.remaining());
            buf.put_slice(&data[pos..pos + n]);
            self.prefix.set_position((pos + n) as u64);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

/// Spawn a REAL full-duplex WebSocket PTY worker (with local `AlacrittyEmulator`) for a peered
/// machine pane over `web.sock` `/api/machines/{id}/ws/raw` — giving full 24-bit TrueColor,
/// real cursor positioning, zero-polling live streaming, instant keystrokes, resize, and scroll
/// (identical to local panes and the Web UI!). Automatically falls back to `bus.sock` polling
/// only if the Web bridge is unavailable.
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
        let mut cur_size = (initial_size.0.max(20), initial_size.1.max(4));

        // Primary path: real full-duplex WebSocket PTY stream (with automatic reconnect).
        let mut ws_failures = 0u32;
        while ws_failures < 3 {
            match connect_remote_pty_ws(
                &runtime_dir,
                &machine_id,
                &seat_id,
                cur_size.0,
                cur_size.1,
            )
            .await
            {
                Ok((raw_r, mut ws_w, leftover)) => {
                    ws_failures = 0;
                    let mut ws_r = PrefixedReader {
                        prefix: std::io::Cursor::new(leftover),
                        inner: raw_r,
                    };
                    let mut emu = AlacrittyEmulator::new(cur_size.0, cur_size.1);
                    // Fetch prior remote scrollback ANSI lines (best-effort, bounded timeout)
                    // so scrolling up on remote panes immediately reveals real remote history!
                    let (mut remote_alt_screen, mut pending_scrollback): (bool, Vec<String>) =
                        match bus_rpc_call(
                            &runtime_dir,
                            "session.pane.read",
                            json!({
                                "_machine": machine_id,
                                "target": seat_id,
                                "source": "scrollback",
                                "format": "ansi",
                                "lines": 800,
                            }),
                            Duration::from_millis(650),
                        )
                        .await
                        {
                            Ok(r) => {
                                let alt = r["alt_screen"].as_bool().unwrap_or(false);
                                let sb_total = r["scrollback_lines"].as_u64().unwrap_or(0) as usize;
                                let total_lines = r["total_lines"].as_u64().unwrap_or(0) as usize;
                                let lines = if alt || sb_total == 0 {
                                    Vec::new()
                                } else {
                                    r["lines"]
                                        .as_array()
                                        .map(|arr| {
                                            let start_idx = total_lines.saturating_sub(arr.len());
                                            let sb_in_arr =
                                                sb_total.saturating_sub(start_idx).min(arr.len());
                                            arr.iter()
                                                .take(sb_in_arr)
                                                .filter_map(|v| v.as_str().map(String::from))
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                };
                                (alt, lines)
                            }
                            Err(_) => (false, Vec::new()),
                        };
                    let mut seeded_scrollback = false;
                    let _ = pty_tx.send(PtyInbound::Status {
                        seat_id: key.clone(),
                        alive: true,
                    });

                    // Notify remote host of exact pane geometry immediately
                    let mut daemon_size = cur_size;
                    let mut last_resize_assert = Instant::now();
                    let resize_msg = json!({
                        "type": "resize",
                        "cols": cur_size.0,
                        "rows": cur_size.1,
                    })
                    .to_string();
                    let _ = ws_write_client_frame(&mut ws_w, 0x1, resize_msg.as_bytes()).await;

                    let mut dirty = false;
                    let mut dirty_since = Instant::now();
                    let mut sent_initial_snap = false;
                    let mut last_cursor: (u16, u16) = (u16::MAX, u16::MAX);
                    let mut last_cursor_vis: Option<bool> = None;
                    let mut last_emit = Instant::now() - Duration::from_millis(50);
                    let mut eof_received = false;
                    let mut sync_active = false;
                    let mut sync_started_at = Instant::now();
                    let mut sync_tail: Vec<u8> = Vec::with_capacity(8);

                    let scan_sync = |chunk: &[u8],
                                     active: &mut bool,
                                     started: &mut Instant,
                                     tail: &mut Vec<u8>| {
                        const BEGIN: &[u8] = b"\x1b[?2026h";
                        const END: &[u8] = b"\x1b[?2026l";
                        let mut combined = Vec::with_capacity(tail.len() + chunk.len());
                        combined.extend_from_slice(tail);
                        combined.extend_from_slice(chunk);
                        let mut i = 0usize;
                        while i + 8 <= combined.len() {
                            if &combined[i..i + 8] == BEGIN {
                                // Always refresh sync start timestamp on every BEGIN so back-to-back
                                // full-screen frames during rapid scrolling never expire mid-frame!
                                *started = Instant::now();
                                *active = true;
                                i += 8;
                            } else if &combined[i..i + 8] == END {
                                *active = false;
                                i += 8;
                            } else {
                                i += 1;
                            }
                        }
                        tail.clear();
                        let keep = combined.len().min(7);
                        tail.extend_from_slice(&combined[combined.len() - keep..]);
                    };

                    let emit_emu_update = |emu: &mut AlacrittyEmulator,
                                           sent_snap: &mut bool,
                                           prev_cursor: &mut (u16, u16),
                                           prev_cursor_vis: &mut Option<bool>,
                                           dims: (u16, u16),
                                           tx: &mpsc::UnboundedSender<PtyInbound>,
                                           k: &str|
                     -> bool {
                        let vis = emu.cursor_visible();
                        if *prev_cursor_vis != Some(vis) {
                            *prev_cursor_vis = Some(vis);
                            if tx
                                .send(PtyInbound::CursorVisible {
                                    seat_id: k.to_string(),
                                    visible: vis,
                                })
                                .is_err()
                            {
                                return false;
                            }
                        }
                        let scroll_offset = emu.display_offset();
                        if !*sent_snap {
                            let snap = emu.snapshot();
                            *prev_cursor = (snap.cursor_x, snap.cursor_y);
                            *sent_snap = true;
                            return tx
                                .send(PtyInbound::Snapshot {
                                    seat_id: k.to_string(),
                                    snap,
                                    scroll_offset,
                                })
                                .is_ok();
                        }
                        let dirty_rows = emu.take_dirty_rows();
                        let cur = emu.cursor();
                        if dirty_rows.is_empty() && cur == *prev_cursor {
                            return true;
                        }
                        *prev_cursor = cur;
                        tx.send(PtyInbound::Diff {
                            seat_id: k.to_string(),
                            diff: ScreenDiffPacket {
                                cols: dims.0,
                                rows: dims.1,
                                cursor_x: cur.0,
                                cursor_y: cur.1,
                                dirty_rows,
                            },
                            scroll_offset,
                        })
                        .is_ok()
                    };

                    loop {
                        let flush_sleep = if dirty {
                            if sync_active {
                                Duration::from_millis(16)
                            } else {
                                Duration::from_millis(4)
                            }
                        } else {
                            Duration::from_secs(30)
                        };
                        tokio::select! {
                            biased;
                            Some(bytes) = input_rx.recv() => {
                                let mut buf = bytes;
                                while let Ok(more) = input_rx.try_recv() {
                                    buf.extend_from_slice(&more);
                                }
                                let was_scrolled = emu.display_offset() > 0;
                                emu.scroll_to_bottom();
                                if was_scrolled {
                                    sent_initial_snap = false;
                                    if !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key) {
                                        return;
                                    }
                                }
                                if daemon_size != cur_size
                                    || last_resize_assert.elapsed() >= Duration::from_millis(500)
                                {
                                    last_resize_assert = Instant::now();
                                    let rmsg = json!({
                                        "type": "resize",
                                        "cols": cur_size.0,
                                        "rows": cur_size.1,
                                    })
                                    .to_string();
                                    if ws_write_client_frame(&mut ws_w, 0x1, rmsg.as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                                let send_res = match String::from_utf8(buf) {
                                    Ok(txt) => {
                                        let payload = json!({ "type": "input", "data": txt }).to_string();
                                        ws_write_client_frame(&mut ws_w, 0x1, payload.as_bytes()).await
                                    }
                                    Err(e) => {
                                        ws_write_client_frame(&mut ws_w, 0x2, &e.into_bytes()).await
                                    }
                                };
                                if send_res.is_err() {
                                    break;
                                }
                            }
                            Some((c, r)) = resize_rx.recv() => {
                                let mut latest = (c.max(20), r.max(4));
                                while let Ok((nc, nr)) = resize_rx.try_recv() {
                                    latest = (nc.max(20), nr.max(4));
                                }
                                if latest != cur_size || latest != daemon_size {
                                    let emu_changed = latest != cur_size;
                                    cur_size = latest;
                                    last_resize_assert = Instant::now();
                                    if emu_changed {
                                        emu.resize(cur_size.0, cur_size.1);
                                        sent_initial_snap = false;
                                    }
                                    let msg = json!({
                                        "type": "resize",
                                        "cols": cur_size.0,
                                        "rows": cur_size.1,
                                    })
                                    .to_string();
                                    if ws_write_client_frame(&mut ws_w, 0x1, msg.as_bytes()).await.is_err() {
                                        break;
                                    }
                                    if emu_changed
                                        && !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key)
                                    {
                                        return;
                                    }
                                }
                            }
                            Some((delta, col, row)) = scroll_rx.recv() => {
                                let mut total_delta = delta;
                                let mut last_pos = (col, row);
                                while let Ok((d, c, r)) = scroll_rx.try_recv() {
                                    total_delta = total_delta.saturating_add(d);
                                    last_pos = (c, r);
                                }
                                let prev_off = emu.display_offset();
                                match emu.scroll_or_route(total_delta) {
                                    ScrollOutcome::ScrolledViewport => {
                                        let new_off = emu.display_offset();
                                        if new_off != prev_off {
                                            sent_initial_snap = false;
                                            if !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key) {
                                                return;
                                            }
                                        } else if emu.history_size() == 0 && new_off == 0 {
                                            // Local scrollback is empty (e.g. already-running remote mouse-mode/
                                            // alt-screen app like opencode/vim on an older host): forward scroll
                                            // to the remote host so its PTY routes wheel/arrow events natively!
                                            let payload = json!({
                                                "type": "scroll",
                                                "delta": total_delta,
                                                "col": last_pos.0.saturating_add(1),
                                                "row": last_pos.1.saturating_add(1),
                                            })
                                            .to_string();
                                            if ws_write_client_frame(&mut ws_w, 0x1, payload.as_bytes()).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    ScrollOutcome::ForwardMouseWheel => {
                                        // Send 1 wheel notch per tick (or 2 for coalesced bursts) matching
                                        // Ghostty/Kitty/local PtyManager::scroll — never amplify 1 wheel notch
                                        // into 3-5 full-screen redraws in alt-screen TUIs like OpenCode!
                                        let steps = (total_delta.unsigned_abs() / 3).clamp(1, 2);
                                        // Lattice PTY convention: delta < 0 = ScrollUp (button 64), delta > 0 = ScrollDown (button 65).
                                        let btn = if total_delta < 0 { 64 } else { 65 };
                                        let cx = last_pos.0.saturating_add(1);
                                        let cy = last_pos.1.saturating_add(1);
                                        let seq = format!("\x1b[<{btn};{cx};{cy}M").repeat(steps as usize);
                                        let payload = json!({ "type": "input", "data": seq }).to_string();
                                        if ws_write_client_frame(&mut ws_w, 0x1, payload.as_bytes()).await.is_err() {
                                            break;
                                        }
                                    }
                                    ScrollOutcome::ForwardAltArrows => {
                                        let steps = total_delta.unsigned_abs().clamp(1, 5);
                                        let seq = if total_delta < 0 { "\x1b[A" } else { "\x1b[B" }.repeat(steps as usize);
                                        let payload = json!({ "type": "input", "data": seq }).to_string();
                                        if ws_write_client_frame(&mut ws_w, 0x1, payload.as_bytes()).await.is_err() {
                                            break;
                                        }
                                    }
                                    ScrollOutcome::NoOp => {}
                                }
                            }
                            frame = ws_read_server_msg(&mut ws_r) => {
                                match frame {
                                    Ok(Some(WsInbound::Binary(data))) => {
                                        if !data.is_empty() {
                                            let was_sync = sync_active;
                                            scan_sync(&data, &mut sync_active, &mut sync_started_at, &mut sync_tail);
                                            emu.feed(&data);
                                            let _ = emu.take_pty_replies();
                                            if !dirty {
                                                dirty = true;
                                                dirty_since = Instant::now();
                                            }
                                            let hold = sync_active
                                                && sync_started_at.elapsed() < Duration::from_millis(250);
                                            let sync_just_ended = was_sync && !sync_active;
                                            if !hold
                                                && (sync_just_ended
                                                    || (dirty_since.elapsed() >= Duration::from_millis(12)
                                                        && last_emit.elapsed() >= Duration::from_millis(16)))
                                            {
                                                dirty = false;
                                                last_emit = Instant::now();
                                                if !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key) {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    Ok(Some(WsInbound::Text(txt))) => {
                                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                            match v["type"].as_str().unwrap_or("") {
                                                "geometry" => {
                                                    if let (Some(c), Some(r)) = (
                                                        v["cols"].as_u64(),
                                                        v["rows"].as_u64(),
                                                    ) {
                                                        let dims = ((c as u16).max(10), (r as u16).max(4));
                                                        daemon_size = dims;
                                                        let _ = pty_tx.send(PtyInbound::DaemonResized {
                                                            seat_id: key.clone(),
                                                            cols: dims.0,
                                                            rows: dims.1,
                                                        });
                                                    }
                                                }
                                                "init" | "output" => {
                                                    if v["type"].as_str() == Some("init")
                                                        && let (Some(c), Some(r)) = (
                                                            v["cols"].as_u64(),
                                                            v["rows"].as_u64(),
                                                        )
                                                    {
                                                        let dims = ((c as u16).max(10), (r as u16).max(4));
                                                        daemon_size = dims;
                                                        let _ = pty_tx.send(PtyInbound::DaemonResized {
                                                            seat_id: key.clone(),
                                                            cols: dims.0,
                                                            rows: dims.1,
                                                        });
                                                    }
                                                    if v["type"].as_str() == Some("init") && !seeded_scrollback {
                                                        seeded_scrollback = true;
                                                        let init_alt = v["alt_screen"].as_bool().unwrap_or(remote_alt_screen);
                                                        let init_mouse = v["mouse_mode"].as_bool().unwrap_or(false);
                                                        remote_alt_screen = init_alt;
                                                        if init_alt {
                                                            emu.feed(b"\x1b[?1049h");
                                                        } else if !pending_scrollback.is_empty() {
                                                            let mut seed = String::with_capacity(pending_scrollback.len() * 64 + 64);
                                                            seed.push_str("\x1b[?7l");
                                                            for line in pending_scrollback.drain(..) {
                                                                seed.push_str(&line);
                                                                seed.push_str("\x1b[0m\r\n");
                                                            }
                                                            // Push all scrollback lines cleanly above the visible viewport
                                                            // before init's `\x1b[2J\x1b[H` paints the live viewport!
                                                            for _ in 0..cur_size.1 {
                                                                seed.push_str("\r\n");
                                                            }
                                                            seed.push_str("\x1b[?7h");
                                                            emu.feed(seed.as_bytes());
                                                        }
                                                        if init_mouse {
                                                            emu.feed(b"\x1b[?1000h\x1b[?1006h");
                                                        }
                                                    }
                                                    if let Some(d) = v["data"].as_str()
                                                        && !d.is_empty()
                                                    {
                                                        scan_sync(d.as_bytes(), &mut sync_active, &mut sync_started_at, &mut sync_tail);
                                                        emu.feed(d.as_bytes());
                                                        let _ = emu.take_pty_replies();
                                                        let hold = sync_active
                                                            && sync_started_at.elapsed() < Duration::from_millis(250);
                                                        if hold {
                                                            dirty = true;
                                                        } else {
                                                            dirty = false;
                                                            last_emit = Instant::now();
                                                            if !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key) {
                                                                return;
                                                            }
                                                        }
                                                    }
                                                }
                                                "attached" => {
                                                    let _ = pty_tx.send(PtyInbound::Status {
                                                        seat_id: key.clone(),
                                                        alive: true,
                                                    });
                                                }
                                                "eof" => {
                                                    eof_received = true;
                                                    let _ = pty_tx.send(PtyInbound::Status {
                                                        seat_id: key.clone(),
                                                        alive: false,
                                                    });
                                                    break;
                                                }
                                                "error" => break,
                                                _ => {}
                                            }
                                        }
                                    }
                                    Ok(Some(WsInbound::Ping(pl))) => {
                                        let _ = ws_write_client_frame(&mut ws_w, 0xA, &pl).await;
                                    }
                                    Ok(Some(WsInbound::Close)) | Ok(None) | Err(_) => break,
                                }
                            }
                            _ = tokio::time::sleep(flush_sleep) => {
                                if dirty {
                                    if sync_active && sync_started_at.elapsed() < Duration::from_millis(250) {
                                        continue;
                                    }
                                    sync_active = false;
                                    dirty = false;
                                    last_emit = Instant::now();
                                    if !emit_emu_update(&mut emu, &mut sent_initial_snap, &mut last_cursor, &mut last_cursor_vis, cur_size, &pty_tx, &key) {
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    if eof_received {
                        let _ = pty_tx.send(PtyInbound::Disconnected { seat_id: key });
                        return;
                    }
                    // Transient WS disconnect: brief pause then reconnect transparently
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                Err(_) => {
                    ws_failures += 1;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }

        // Fallback when Web bridge (`web.sock` / HTTP port) is not running: bus.sock RPC mode.
        let mut bus = BusClient::new(&runtime_dir);
        let mut last_lines: Vec<String> = Vec::new();
        let mut last_activity = Instant::now();
        let wake = std::sync::Arc::new(Notify::new());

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
                        while scroll_rx.try_recv().is_ok() {}
                    }
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(cadence) => {}
                }
            }
            first_poll = false;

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
                                scroll_offset: 0,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            }
        }
    });

    (input_tx, resize_tx, scroll_tx, handle.abort_handle())
}
