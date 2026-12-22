//! Always-on pure-Rust Streamable-HTTP MCP server embedded directly inside `lattice-daemon`.
//!
//! Eliminates per-session child-process startup (`lattice mcp` spawn) and UDS hops by serving
//! MCP JSON-RPC (`initialize`, `tools/list`, `tools/call`) over loopback HTTP/1.1 keep-alive
//! directly against in-process `DaemonState` (`Storage` + `SeatMailboxHub` + `PtyManager`).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::{ClientRole, DaemonState, TransportProvenance, VirtualAgentRecord, dispatch, session};

const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_SESSION_ENTRIES: usize = 4096;
pub const DEFAULT_ALWAYS_ON_MCP_PORT: u16 = 3481;

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn clean_virtual_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(32));
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            if out.len() >= 32 {
                break;
            }
        }
    }
    if out.is_empty() {
        "agent".to_string()
    } else {
        out
    }
}

fn mcp_session_claimed_seats(
) -> &'static std::sync::RwLock<std::collections::HashMap<String, std::collections::HashSet<String>>>
{
    static MAP: OnceLock<
        std::sync::RwLock<std::collections::HashMap<String, std::collections::HashSet<String>>>,
    > = OnceLock::new();
    MAP.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

fn is_multiplexed_mcp_session(msid: Option<&str>) -> bool {
    let Some(sid) = msid.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    mcp_session_claimed_seats()
        .read()
        .ok()
        .and_then(|m| m.get(sid).map(|set| set.len() >= 2))
        .unwrap_or(false)
}

fn sanitize_transport_seat(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("{env:")
        || trimmed.contains("${")
        || trimmed.eq_ignore_ascii_case("undefined")
        || trimmed.eq_ignore_ascii_case("null")
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn resolve_explicit_caller_seat(state: &DaemonState, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("orchestrator")
        || trimmed.eq_ignore_ascii_case("orchestrator:main")
    {
        return "orchestrator:main".to_string();
    }
    let doc = session::load_arc(&state.data_dir);
    if let Some(hit) = session::resolve_target(&doc, trimmed) {
        return hit.seat_id;
    }
    if let Ok(va) = state.virtual_agents.read()
        && let Some(rec) = va
            .values()
            .find(|r| r.seat_id.eq_ignore_ascii_case(trimmed) || r.name.eq_ignore_ascii_case(trimmed))
    {
        return rec.seat_id.clone();
    }
    if let Some(active_seat) = state.engine.resolve_active_seat(trimmed, None) {
        return active_seat.seat_id;
    }
    trimmed.to_string()
}

fn bind_mcp_session_seat(state: &DaemonState, msid: &str, seat: &str) {
    if let Ok(mut map) = state.mcp_session_seats.write() {
        if map.len() >= MAX_MCP_SESSION_ENTRIES && !map.contains_key(msid) {
            if let Some(evict_key) = map.keys().next().cloned() {
                map.remove(&evict_key);
            }
        }
        map.insert(msid.to_string(), seat.to_string());
    }
    if let Ok(mut claimed) = mcp_session_claimed_seats().write() {
        if claimed.len() >= MAX_MCP_SESSION_ENTRIES && !claimed.contains_key(msid) {
            if let Some(evict_key) = claimed.keys().next().cloned() {
                claimed.remove(&evict_key);
            }
        }
        claimed
            .entry(msid.to_string())
            .or_default()
            .insert(seat.to_string());
    }
}

/// Loads or creates a stable `0600` bearer token under `<data_dir>/mcp.token` so
/// `lattice mcp install --all` configs survive daemon restarts and upgrades cleanly.
pub fn load_or_create_persistent_mcp_token(data_dir: &Path) -> String {
    let tok_path = data_dir.join("mcp.token");
    if let Ok(raw) = std::fs::read_to_string(&tok_path) {
        let trimmed = raw.trim();
        if trimmed.len() >= 32
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return trimmed.to_string();
        }
    }
    let fresh = format!(
        "ltmcp_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let _ = lattice_core::platform::ensure_private_dir(data_dir);
    let _ = lattice_core::platform::write_private_atomic(&tok_path, fresh.as_bytes());
    fresh
}

pub struct AlwaysOnMcpHandle {
    pub port: u16,
    pub url: String,
    pub token: String,
    pub task: tokio::task::JoinHandle<()>,
}

pub fn team_mcp_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "name": "whoami",
            "description": "Identify your own seat name, role, workspace, unread inbox count, and online teammates. Call this first when collaborating. Pass `name` to claim a clear role, or `as_seat`/`seat_id` to pin identity on shared MCP sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Optional semantic role/name to claim for yourself (e.g. 'architect', 'backend', 'security', 'ux')." },
                    "as_seat": { "type": "string", "description": "Optional explicit seat ID or pane name to pin identity when multiple agents share one MCP session." },
                    "seat_id": { "type": "string", "description": "Alias for `as_seat`." },
                    "compact": { "type": "boolean", "description": "Return compact payload without duplicate peer arrays (default true)." }
                }
            }
        }),
        json!({
            "name": "list_teammates",
            "description": "List all live agents currently online with explicit `kind` (`'pane'` = persistent visible terminal tab/split, `'seat'` = headless background worker spawned by a controller/orchestrator, `'orchestrator'` = main orchestrator, `'virtual_mcp'` = direct MCP session), semantic names, `seat_id`, `parent_seat`, status, unread counts, and addresses so you can message ANY of them directly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_seat": { "type": "string", "description": "Optional explicit seat ID or pane name to resolve `self` and workspace scope deterministically." },
                    "seat_id": { "type": "string", "description": "Alias for `as_seat`." },
                    "workspace_id": { "type": "string", "description": "Optional workspace ID or name to filter teammates." },
                    "include_self": { "type": "boolean", "description": "Include your own entry in the list (default: true)." },
                    "scope": { "type": "string", "enum": ["workspace", "all"], "description": "Filter to current workspace teammates (default: 'workspace') or list all workspaces ('all')." },
                    "compact": { "type": "boolean", "description": "Return compact roster without duplicate `agents`/`matches` arrays (reduces token usage 3x)." }
                }
            }
        }),
        json!({
            "name": "send_message",
            "description": "[MESSAGING] Send a direct, structured, sub-millisecond message to ANY live Pane Agent (`kind:'pane'`) OR background Seat Agent (`kind:'seat'`) — local or cross-machine (`name@machine`). Works 4-way (Pane↔Pane, Pane↔Seat, Seat↔Seat). Supports arbitrary multiline Markdown/JSON/code and isolated lanes (`lane`, `thread_id`, `priority`). Never use `pane_run` or shell commands to message agents.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Recipient teammate name, role, seat ID, pane address, or `name@machine`." },
                    "target": { "type": "string", "description": "Alias for `to` (recipient name, role, seat ID, or `name@machine`)." },
                    "recipient": { "type": "string", "description": "Alias for `to`." },
                    "from": { "type": "string", "description": "Optional explicit sender seat ID or role name." },
                    "as_seat": { "type": "string", "description": "Alias for `from` (pin sender identity on shared MCP sessions)." },
                    "message": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Full message text (string or array of lines; multiline Markdown, code, or JSON supported losslessly)." },
                    "text": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Alias for `message`." },
                    "subject": { "type": "string", "description": "Optional concise topic/subject line." },
                    "lane": { "type": "string", "description": "Optional isolated conversation lane (e.g. 'design', 'security', 'urgent'). Defaults to thread or sender so concurrent senders never collide." },
                    "thread_id": { "type": "string", "description": "Optional thread/correlation ID to group a multi-turn discussion." },
                    "priority": { "type": "integer", "description": "Optional priority (-100..100, default 0). Higher-priority lanes sort ahead of lower ones." },
                    "no_reply_needed": { "type": "boolean", "description": "Set true on final closing acknowledgements so the recipient knows no further reply is needed." }
                }
            }
        }),
        json!({
            "name": "check_inbox",
            "description": "Read unread messages sent to you by teammates as clean structured JSON grouped fairly across conversation lanes. Pass `as_seat`/`seat_id` when sharing an MCP session with other agents (unpinned shared sessions automatically disable auto-ack to prevent acknowledging another seat's messages).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_seat": { "type": "string", "description": "Explicit seat ID or role name to read your exact inbox deterministically." },
                    "seat_id": { "type": "string", "description": "Optional explicit seat ID or pane name (defaults to your claimed seat)." },
                    "target": { "type": "string", "description": "Optional alias for seat_id (pane name, role, or seat ID)." },
                    "strict_identity": { "type": "boolean", "description": "If true, error instead of falling back when a shared MCP session has no explicit seat pin." },
                    "lane": { "type": "string", "description": "Optional filter to read only one conversation lane." },
                    "from": { "type": "string", "description": "Optional filter by sender name/seat." },
                    "thread_id": { "type": "string", "description": "Optional filter by thread ID." },
                    "unread_only": { "type": "boolean", "description": "If true (default), return only unread pending messages." },
                    "mark_read": { "type": "boolean", "description": "If true (default), mark returned unread messages as read (forced false on unpinned shared MCP sessions)." },
                    "limit": { "type": "integer", "description": "Max messages to return (default 20)." }
                }
            }
        }),
        json!({
            "name": "inbox_peek",
            "description": "Non-destructively peek at unread teammate messages WITHOUT marking them read (`mark_read: false`). Safe to call anytime even on shared MCP sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_seat": { "type": "string", "description": "Optional explicit seat ID or role name." },
                    "seat_id": { "type": "string", "description": "Optional alias for `as_seat`." },
                    "target": { "type": "string", "description": "Optional alias for `as_seat`." },
                    "lane": { "type": "string" },
                    "from": { "type": "string" },
                    "thread_id": { "type": "string" },
                    "unread_only": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "wait_for_message",
            "description": "Wait efficiently (event-driven, zero polling, sub-millisecond wakeup) until teammate message(s) or replies arrive. Supports `min_messages` to collect multiple concurrent replies in ONE call and multi-lane filtering (`lane`, `from`, `thread_id`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_seat": { "type": "string", "description": "Explicit seat ID or role name to wait on your exact mailbox." },
                    "seat_id": { "type": "string", "description": "Optional explicit seat ID or pane name (defaults to your claimed seat)." },
                    "target": { "type": "string", "description": "Optional alias for seat_id." },
                    "strict_identity": { "type": "boolean", "description": "If true, error when called on an unpinned shared MCP session without `as_seat`/`seat_id`." },
                    "timeout_ms": { "type": "integer", "description": "Max wait time in milliseconds (default 10000, max 120000)." },
                    "min_messages": { "type": "integer", "description": "Optional minimum number of messages to collect before returning early (default 1)." },
                    "lane": { "type": "string", "description": "Optional lane filter." },
                    "from": { "type": "string", "description": "Optional sender name or seat filter." },
                    "thread_id": { "type": "string", "description": "Optional thread/correlation ID filter." },
                    "mark_read": { "type": "boolean", "description": "Mark received messages as read (default true; forced false on unpinned shared sessions)." }
                }
            }
        }),
        json!({
            "name": "reply_message",
            "description": "Reply directly to a received teammate message (preserving its exact lane and thread_id so concurrent multi-sender conversations never cross wires). Pass `msg_id`, or omit `msg_id` to reply to your most recent sender.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_seat": { "type": "string", "description": "Optional explicit sender seat ID or role name." },
                    "from": { "type": "string", "description": "Alias for `as_seat`." },
                    "message": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Reply body text (string or array of lines)." },
                    "msg_id": { "type": "string", "description": "Message ID (`am_...`) to reply to (omit to reply to your latest sender)." },
                    "lane": { "type": "string", "description": "Optional lane override." },
                    "no_reply_needed": { "type": "boolean", "description": "Set true on final closing acknowledgements so the teammate knows the thread is closed." }
                },
                "required": ["message"]
            }
        }),
        json!({
            "name": "pane_read",
            "description": "[PANE AGENT] Non-disruptive full-session read-back of a persistent visible terminal PANE (10,000-line scrollback, alt-screen history, or transcript) with ZERO viewport scrolling or interruption. (For headless background Seat Agents spawned via `seat_spawn`, use `seat_read`.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Pane name, seat ID, role, or w:t:p address." },
                    "source": { "type": "string", "enum": ["auto", "all", "recent", "recent_unwrapped", "transcript", "visible"], "description": "History source (default 'auto')." },
                    "all": { "type": "boolean", "description": "Set true to read the entire session history." },
                    "lines": { "type": "integer", "description": "Max lines to return (default 200; omit with all=true for full history)." },
                    "offset": { "type": "integer", "description": "0-based line offset for paginating large sessions." },
                    "format": { "type": "string", "enum": ["text", "ansi"] },
                    "logical_lines": { "type": "boolean", "description": "Unwrap viewport-wrapped alt-screen lines into clean logical lines and deduplicate adjacent viewport fragments." },
                    "strip_chrome": { "type": "boolean", "description": "Strip TUI box-drawing borders and repeated status/keybind chrome lines for cleaner peer context." },
                    "query": { "type": "string", "description": "Case-insensitive search (supports `|` alternation) across full session history, returning only matching lines + context." },
                    "context_lines": { "type": "integer", "description": "Context lines around each `query` match (default 2, max 20)." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID to read across the mesh." }
                },
                "required": ["target"]
            }
        }),
        // ── Controller Seat Agent Tools (Headless Background Workers, Auto-Shutdown on Finish) ──
        json!({
            "name": "seat_spawn",
            "description": "[SEAT AGENT] Spin up a headless, task-scoped background SEAT AGENT (like the Orchestrator does) so a Pane Agent acting as a Controller can delegate parallel work without opening visible terminal tabs. Runs a real coding harness (opencode/codex/claude/agy/grok/mock), wires Lattice MCP automatically, auto-notifies your inbox on lane `seat:<role>` when finished, and IMMEDIATELY shuts down its background process on completion (zero idle RAM leak). Supports `machine` for remote offload and `workspace_mode: 'isolated_worktree'` for safe parallel git edits. (Use `pane_open` only for persistent visible terminal tabs; use `send_message` to talk to live seats or panes.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": { "type": "string", "description": "Short worker role name (e.g. 'reviewer', 'security-audit', 'test-writer', 'backend')." },
                    "prompt": { "type": "string", "description": "Complete task prompt for the background Seat Agent." },
                    "harness": { "type": "string", "description": "Optional coding harness ('opencode', 'codex', 'claude', 'agy', 'grok', 'cursor-agent', 'mock'). Defaults to host's default installed harness." },
                    "model": { "type": "string", "description": "Optional model override for the seat harness." },
                    "reasoning_effort": { "type": "string", "description": "Optional reasoning effort override ('low', 'medium', 'high')." },
                    "cwd": { "type": "string", "description": "Working directory (defaults to your pane's cwd)." },
                    "workspace_mode": { "type": "string", "enum": ["shared", "isolated_worktree", "read_only"], "description": "'shared' (default), 'isolated_worktree' (dedicated git worktree branch for safe parallel edits), or 'read_only'." },
                    "timeout_secs": { "type": "integer", "description": "Safety timeout in seconds (default 600, max 3600). Seat auto-kills on timeout." },
                    "wait": { "type": "boolean", "description": "If false (default), return immediately with `seat_id` so you can fan out multiple seats in parallel. If true, block until finished and return the final result directly." },
                    "notify_parent": { "type": "boolean", "description": "If true (default), automatically send the seat's final result to your inbox on lane `seat:<role>` when finished." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID (from machines_list) to spawn the background Seat Agent on." },
                    "as_seat": { "type": "string", "description": "Optional explicit controller parent seat ID." }
                },
                "required": ["role", "prompt"]
            }
        }),
        json!({
            "name": "seat_list",
            "description": "[SEAT AGENT] List live (and optionally completed) background SEAT AGENTS spawned by you or by orchestrator runs. Distinct from persistent terminal PANE AGENTS (`list_teammates` returns both panes and live seats with explicit `kind: 'pane' | 'seat'`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mine_only": { "type": "boolean", "description": "If true, only list seats spawned by your own controller seat." },
                    "parent_seat": { "type": "string", "description": "Optional explicit parent controller seat ID filter." },
                    "run_id": { "type": "string", "description": "Optional specific run_id (`run_...` or `ctrl_...`) filter." },
                    "include_inactive": { "type": "boolean", "description": "Include recently completed/failed/cancelled seats (default false — only live running seats)." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID." }
                }
            }
        }),
        json!({
            "name": "seat_status",
            "description": "[SEAT AGENT] Inspect one background SEAT AGENT's live state (`running`, `completed`, `failed`, `cancelled`, `timed_out`), harness, parent controller, elapsed time, live tail preview, and final `result`/`error` (even after auto-shutdown).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat_id": { "type": "string", "description": "Seat ID (`ctrl_...:role` or `run_...:role`) or role name." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID." }
                },
                "required": ["seat_id"]
            }
        }),
        json!({
            "name": "seat_wait",
            "description": "[SEAT AGENT] Event-driven, zero-polling wait for one or more spawned SEAT AGENTs (`seat_id` or `seat_ids`) to finish and return all structured results. Ideal after parallel `seat_spawn` fan-out.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat_id": { "type": "string", "description": "Single seat ID to wait for." },
                    "seat_ids": { "type": "array", "items": { "type": "string" }, "description": "Array of seat IDs to collect." },
                    "wait_all": { "type": "boolean", "description": "If true (default), wait until ALL listed seats finish; if false, return as soon as the first finishes." },
                    "timeout_ms": { "type": "integer", "description": "Max wait time in ms (default 120000)." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID." }
                }
            }
        }),
        json!({
            "name": "seat_read",
            "description": "[SEAT AGENT] Read a background SEAT AGENT's live terminal output (while running) or its captured final result and persisted transcript (after auto-shutdown). (For persistent visible terminal panes, use `pane_read`.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat_id": { "type": "string", "description": "Seat ID (`ctrl_...:role` or `run_...:role`) or role name." },
                    "lines": { "type": "integer", "description": "Max live tail lines to return (default 120)." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID." }
                },
                "required": ["seat_id"]
            }
        }),
        json!({
            "name": "seat_stop",
            "description": "[SEAT AGENT] Immediately cancel and shut down a running background SEAT AGENT, killing its PTY/process and unreferencing it from active seats.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat_id": { "type": "string", "description": "Seat ID (`ctrl_...:role` or `run_...:role`) or role name to stop." },
                    "reason": { "type": "string", "description": "Optional cancellation reason." },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID." }
                },
                "required": ["seat_id"]
            }
        }),
    ]
}

pub fn orchestrator_mcp_tool_schemas() -> Vec<Value> {
    let mut tools = team_mcp_tool_schemas();
    tools.extend(vec![
        json!({
            "name": "dag_create",
            "description": "Create a live task DAG with dependencies & owners (e.g. nodes: 'a:Design@architect,b:Backend>a@backend,c:Security>a@security,d:Merge>b+c@architect'). Rejects cycles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "nodes": { "type": "string", "description": "Compact shorthand: id:Title>dep1+dep2@Owner,..." },
                    "workspace": { "type": "string" }
                },
                "required": ["name", "nodes"]
            }
        }),
        json!({
            "name": "dag_status",
            "description": "Inspect live DAG progress, node statuses, owners, and currently ready (unlocked) nodes.",
            "inputSchema": {
                "type": "object",
                "properties": { "dag_id": { "type": "string" } }
            }
        }),
        json!({
            "name": "dag_update",
            "description": "Transition a DAG node (`start`, `done`, `pass`, `fail`, `skip`, `rework`, `note`) and return newly unlocked downstream `ready_nodes`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node": { "type": "string" },
                    "action": { "type": "string", "enum": ["start", "done", "pass", "fail", "skip", "rework", "note"] },
                    "owner": { "type": "string" },
                    "note": { "type": "string" },
                    "dag_id": { "type": "string" }
                },
                "required": ["node", "action"]
            }
        }),
        json!({
            "name": "dag_batch",
            "description": "Apply multiple DAG node transitions atomically in one sub-ms call. Accepts EITHER a structured JSON array `[{action, node, result?, owner?}]` (recommended when notes contain `,`, `=`, `@`) OR a comma-separated string (`start:a,pass:a=ok,run:b=\"12/12 passed, 0 failed\"`). Supported verbs: `start`, `pass`, `done`, `run`/`complete` (atomic start+done for ready nodes), `fail`, `skip`, `rework`, `pending`, `note`. Pass `dry_run: true` to validate without mutating.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ops": {
                        "anyOf": [
                            { "type": "string" },
                            {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "action": { "type": "string", "enum": ["start", "pass", "done", "run", "complete", "fail", "skip", "rework", "pending", "note"] },
                                        "node": { "type": "string" },
                                        "result": { "type": "string" },
                                        "note": { "type": "string" },
                                        "owner": { "type": "string" },
                                        "reason": { "type": "string" }
                                    },
                                    "required": ["action", "node"]
                                }
                            }
                        ],
                        "description": "Structured array of op objects OR comma-separated shorthand (`run:spec=ok,run:code=green`)."
                    },
                    "dag_id": { "type": "string", "description": "Target DAG ID (from dag_create/dag_list) or name." },
                    "seat_id": { "type": "string", "description": "Optional owning seat ID." },
                    "as_seat": { "type": "string", "description": "Alias for `seat_id`." },
                    "dry_run": { "type": "boolean", "description": "If true, validate & simulate transitions returning unlocked nodes without mutating the DAG." }
                },
                "required": ["ops"]
            }
        }),
        json!({
            "name": "pane_open",
            "description": "[PANE AGENT] Open a persistent, visible terminal tab/pane locally or on a remote machine (`machine`) for interactive shells, dev servers, or long-lived interactive sessions. (To delegate a scoped background AI task with auto-shutdown and zero tab clutter, use `seat_spawn` instead.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "program": { "type": "string" },
                    "workspace_id": { "type": "string" },
                    "machine": { "type": "string", "description": "Optional remote machine name/ID (from machines_list) to open the pane on." }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "pane_run",
            "description": "[PANE AGENT] Execute a shell command inside a persistent terminal PANE (`machine` optional). Pass `wait_ms` (1..30000) to capture exit code & output cleanly. (Never use `pane_run` to talk to agents — use `send_message`.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "command": { "type": "string" },
                    "wait_ms": { "type": "integer", "description": "Optional synchronous wait timeout in ms (1..30000). When > 0, captures stdout and exit code cleanly via sentinel." },
                    "machine": { "type": "string" }
                },
                "required": ["target", "command"]
            }
        }),
        json!({
            "name": "pane_close",
            "description": "[PANE AGENT] Close a persistent visible terminal PANE locally or on a remote machine by name, seat ID, or address. (To stop a background Seat Agent, use `seat_stop`.)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "machine": { "type": "string" }
                },
                "required": ["target"]
            }
        }),
        json!({
            "name": "machines_list",
            "description": "List the local machine and all connected remote mesh machines available for cross-machine pane execution, DAGs, queues, and messaging.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "orchestrator_status",
            "description": "Inspect live orchestrator status, active bundle runs, and active worker seats.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        // ── Top 8 Agent-Requested Tools (from 8,000+ live swarm traces & tool_request.json) ──
        json!({
            "name": "dag_inspect",
            "description": "Inspect full details of a DAG or single node (`node_id`), including attempts, notes, durations, and attached `artifacts`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dag_id": { "type": "string" },
                    "node_id": { "type": "string" },
                    "target": { "type": "string" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dag_export",
            "description": "Export a live task DAG as both Mermaid flowchart (`mermaid`) and structured `json`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dag_id": { "type": "string" },
                    "target": { "type": "string" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "file_sync",
            "description": "Direct machine-to-machine file transfer: read `local_path` (or inline `content`/`content_base64`) and write atomically to `path` on local or remote `machine` with SHA-256 verification.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "local_path": { "type": "string", "description": "Optional local source file path to read and transfer directly to `machine`." },
                    "path": { "type": "string", "description": "Absolute destination file path on target machine." },
                    "content": { "type": "string" },
                    "content_base64": { "type": "string" },
                    "machine": { "type": "string" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "diff_review",
            "description": "Compute unified diff and SHA-256 comparison between two file paths (`path_a`, `path_b`) or git diff in `repo` (`base`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path_a": { "type": "string" },
                    "path_b": { "type": "string" },
                    "repo": { "type": "string" },
                    "base": { "type": "string" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "http_request",
            "description": "Send an HTTP request (`url`, `method`, `headers`, `body`, `timeout_ms`) locally or from `machine` and return `{ ok, status_code, latency_ms, body_preview }`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "method": { "type": "string" },
                    "headers": { "type": "object" },
                    "body": {},
                    "timeout_ms": { "type": "integer" },
                    "machine": { "type": "string" }
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "bubble",
            "description": "Lightweight lane-scoped notice: bubble a status/tool/blocker update to teammates or workspace on a lane.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
                    "lane": { "type": "string" },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "workspace": { "type": "string" }
                },
                "required": ["message"]
            }
        }),
        json!({
            "name": "webhook_inbox",
            "description": "Inspect live inbound webhook status and recent webhook configurations.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "dag_list",
            "description": "List all live task DAGs on this machine (or remote `machine`) with progress counts and ready counts.",
            "inputSchema": {
                "type": "object",
                "properties": { "machine": { "type": "string" } }
            }
        }),
        json!({
            "name": "dag_delete",
            "description": "Delete a live task DAG by `dag_id` or `name` (locally or on `machine`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dag_id": { "type": "string" },
                    "name": { "type": "string" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "dag_artifact_attach",
            "description": "Attach a structured build/test/benchmark artifact (`name`, `path`, optional `sha256`, `summary`, `metrics`) to a DAG node.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dag_id": { "type": "string" },
                    "node_id": { "type": "string" },
                    "name": { "type": "string" },
                    "path": { "type": "string" },
                    "sha256": { "type": "string" },
                    "summary": { "type": "string" },
                    "metrics": { "type": "object" },
                    "machine": { "type": "string" }
                },
                "required": ["node_id"]
            }
        }),
        json!({
            "name": "pane_write_file",
            "description": "Write or upload a UTF-8 (`content`) or base64 (`content_base64`) file directly to an absolute `path` locally or on a remote `machine` (no shell heredocs needed; honors files_write policy; returns sha256).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "content_base64": { "type": "string" },
                    "append": { "type": "boolean" },
                    "create_dirs": { "type": "boolean" },
                    "machine": { "type": "string" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "pane_upload",
            "description": "Alias for pane_write_file: upload UTF-8 or base64 file content directly to a local or remote `machine` path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "content_base64": { "type": "string" },
                    "machine": { "type": "string" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "broadcast_message",
            "description": "Fan out one message to multiple teammates (`targets`), an entire `workspace`, or `scope: 'all'` on a `lane` in a single sub-ms call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] },
                    "lane": { "type": "string" },
                    "subject": { "type": "string" },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "workspace": { "type": "string" },
                    "scope": { "type": "string", "enum": ["workspace", "all"] }
                },
                "required": ["message"]
            }
        }),
        json!({
            "name": "service_probe",
            "description": "Probe a local or remote HTTP (`url`) or TCP (`host`, `port`) service endpoint and return `{ ok, status_code, latency_ms, body_preview, error }`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "host": { "type": "string" },
                    "port": { "type": "integer" },
                    "method": { "type": "string" },
                    "headers": { "type": "object" },
                    "body": {},
                    "timeout_ms": { "type": "integer" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "code_exec",
            "description": "Execute a Python/Node/shell script (`script_path`, `code`+`language`, or `command`) headlessly locally or on `machine`, returning structured `{ ok, exit_code, duration_ms, stdout, stderr, tests_run, tests_passed, tests_failed }`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "script_path": { "type": "string" },
                    "command": { "type": "string" },
                    "code": { "type": "string" },
                    "language": { "type": "string", "enum": ["python3", "python", "node", "sh", "bash"] },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "integer" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "test_run",
            "description": "Alias for code_exec: run a test script or command and return structured pass/fail counts and exit code.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "script_path": { "type": "string" },
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "integer" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "benchmark_run",
            "description": "Run a timed N-iteration command benchmark returning min/p50/p95/p99/max latency and optionally attaching the metrics directly to a DAG node (`attach_dag_id`, `attach_node_id`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "script_path": { "type": "string" },
                    "iterations": { "type": "integer" },
                    "warmup": { "type": "integer" },
                    "cwd": { "type": "string" },
                    "timeout_ms": { "type": "integer" },
                    "name": { "type": "string" },
                    "attach_dag_id": { "type": "string" },
                    "attach_node_id": { "type": "string" },
                    "machine": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "webhook_list",
            "description": "List all configured Lattice inbound webhooks.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "webhook_status",
            "description": "Inspect live inbound webhook listener status (port, received/accepted/rejected counts).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "webhook_create",
            "description": "Create or update an inbound webhook endpoint (`slug`, `target_queue`, optional `auth_mode`, `secret_name`, `transform`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "target_queue": { "type": "string" },
                    "auth_mode": { "type": "string" },
                    "auth_format": { "type": "string" },
                    "secret_name": { "type": "string" },
                    "job_type": { "type": "string" },
                    "transform": { "type": "object" }
                },
                "required": ["slug"]
            }
        }),
        json!({
            "name": "webhook_test",
            "description": "Synthetically test/deliver a payload against a configured webhook `slug` (`dry_run`: true|false).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "payload": { "type": "object" },
                    "headers": { "type": "object" },
                    "dry_run": { "type": "boolean" }
                },
                "required": ["slug"]
            }
        }),
        json!({
            "name": "webhook_replay",
            "description": "Replay/re-drive a webhook payload into its configured queue (`slug`, `payload`, optional `headers`, `dry_run`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "payload": { "type": "object" },
                    "headers": { "type": "object" },
                    "dry_run": { "type": "boolean" }
                },
                "required": ["slug"]
            }
        }),
        json!({
            "name": "queue_list",
            "description": "List all Lattice durable work queues and their live depths.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "queue_push",
            "description": "Enqueue a durable job onto a Lattice work queue (`queue`, `payload`, optional `lane`, `job_type`, `priority`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queue": { "type": "string" },
                    "payload": {},
                    "lane": { "type": "string" },
                    "job_type": { "type": "string" },
                    "priority": { "type": "integer" }
                },
                "required": ["queue", "payload"]
            }
        }),
        json!({
            "name": "queue_pull",
            "description": "Lease/pull pending job(s) from a Lattice work queue (`queue`, optional `worker_id`, `lane`, `lease_ms`, `limit`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queue": { "type": "string" },
                    "worker_id": { "type": "string" },
                    "lane": { "type": "string" },
                    "lease_ms": { "type": "integer" },
                    "limit": { "type": "integer" }
                },
                "required": ["queue"]
            }
        }),
        json!({
            "name": "queue_ack",
            "description": "Acknowledge completion of a leased queue job (`job_id`, `worker_id`, `lease_token`, optional `result`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "worker_id": { "type": "string" },
                    "lease_token": { "type": "string" },
                    "result": {}
                },
                "required": ["job_id"]
            }
        }),
        json!({
            "name": "queue_nack",
            "description": "Release/fail a leased queue job (`job_id`, optional `error`, `dead`: true to send to DLQ).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "worker_id": { "type": "string" },
                    "lease_token": { "type": "string" },
                    "error": { "type": "string" },
                    "dead": { "type": "boolean" }
                },
                "required": ["job_id"]
            }
        }),
        json!({
            "name": "queue_peek",
            "description": "Inspect queued jobs without leasing them (`queue`, optional `limit`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queue": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["queue"]
            }
        }),
        json!({
            "name": "queue_dlq_list",
            "description": "List dead-lettered jobs for a queue (`queue`, optional `limit`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queue": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["queue"]
            }
        }),
        json!({
            "name": "queue_dlq_replay",
            "description": "Replay dead-lettered jobs back into their work queue (`queue`, optional `limit`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queue": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["queue"]
            }
        }),
    ]);
    tools
}

/// Spawns the always-on loopback Streamable-HTTP MCP listener on `LATTICE_MCP_PORT` (default
/// stable port `3481`, falling back to `:0` if occupied) with a persistent `<data_dir>/mcp.token`
/// so `lattice mcp install --all` survives daemon restarts cleanly.
pub fn spawn_always_on_mcp_http(
    state: DaemonState,
    runtime_dir: &Path,
    fallback_control_token: String,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<AlwaysOnMcpHandle, String> {
    let preferred_port = std::env::var("LATTICE_MCP_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_ALWAYS_ON_MCP_PORT);
    let std_listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], preferred_port)))
        .or_else(|_| std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))))
        .map_err(|e| format!("bind always-on MCP HTTP listener: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking MCP HTTP listener: {e}"))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| format!("local_addr MCP HTTP listener: {e}"))?
        .port();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let token = load_or_create_persistent_mcp_token(&state.data_dir);

    let manifest = json!({
        "version": 1,
        "transport": "streamable-http",
        "protocol_version": "2024-11-05",
        "bind": "127.0.0.1",
        "port": port,
        "default_port": DEFAULT_ALWAYS_ON_MCP_PORT,
        "persistent_token": true,
        "sse_push": true,
        "url": url,
        "health_url": format!("http://127.0.0.1:{port}/mcp/health"),
        "token": token,
        "pid": std::process::id(),
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("serialize mcp.json: {e}"))?;
    lattice_core::platform::write_private_atomic(&runtime_dir.join("mcp.json"), &manifest_bytes)
        .map_err(|e| format!("write mcp.json: {e}"))?;

    let token_arc = Arc::new(token.clone());
    let fallback_arc = Arc::new(fallback_control_token);
    let mcp_conn_sem = Arc::new(tokio::sync::Semaphore::new(1024));
    let task = tokio::spawn(async move {
        let Ok(listener) = TcpListener::from_std(std_listener) else {
            return;
        };
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((stream, _)) = accept_res else {
                        break;
                    };
                    let Ok(permit) = mcp_conn_sem.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let st = state.clone();
                    let tok = token_arc.clone();
                    let fb = fallback_arc.clone();
                    let srx = shutdown_rx.clone();
                    let sem = mcp_conn_sem.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = handle_http_connection(stream, st, tok, fb, srx, sem).await;
                    });
                }
            }
        }
    });

    Ok(AlwaysOnMcpHandle {
        port,
        url,
        token,
        task,
    })
}

fn parse_query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key && !v.is_empty() {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn write_http_json_with_session(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
    keep_alive: bool,
    session_id: Option<&str>,
) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let sid_hdr = session_id
        .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{sid_hdr}Connection: {conn}\r\nCache-Control: no-store\r\n\r\n",
        payload.len()
    );
    let mut frame = Vec::with_capacity(head.len() + payload.len());
    frame.extend_from_slice(head.as_bytes());
    frame.extend_from_slice(&payload);
    stream.write_all(&frame).await?;
    stream.flush().await
}

async fn write_http_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
    keep_alive: bool,
) -> std::io::Result<()> {
    write_http_json_with_session(stream, status, reason, body, keep_alive, None).await
}

async fn handle_mcp_sse_stream(
    mut stream: TcpStream,
    state: DaemonState,
    seat_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let _session_guard = state.mailbox_hub.register_mcp_session(&seat_id);
    let waiter = state.mailbox_hub.register_waiter(&seat_id);
    let notify = waiter.notify_handle();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\n\r\n: connected\n\n";
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    let mut last_sent_seq = waiter.current_seq();
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(25));
    keepalive.tick().await;

    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let cur_seq = waiter.current_seq();
        if cur_seq > last_sent_seq {
            last_sent_seq = cur_seq;
            let unread = state
                .pending_msg_counts
                .read()
                .ok()
                .and_then(|m| {
                    m.get(&lattice_storage::canonical_seat_slug(&seat_id))
                        .copied()
                })
                .unwrap_or(0);
            let ev = json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {
                    "level": "info",
                    "logger": "lattice.mailbox",
                    "data": {
                        "event": "inbox_updated",
                        "seat_id": seat_id,
                        "inbox_seq": cur_seq,
                        "unread_count": unread
                    }
                }
            });
            let line = format!("event: message\ndata: {}\n\n", ev);
            if stream.write_all(line.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                break;
            }
            continue;
        }

        tokio::select! {
            _ = notified => {}
            _ = keepalive.tick() => {
                if stream.write_all(b": keepalive\n\n").await.is_err() || stream.flush().await.is_err() {
                    break;
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn handle_http_connection(
    mut stream: TcpStream,
    state: DaemonState,
    expected_token: Arc<String>,
    fallback_control_token: Arc<String>,
    shutdown_rx: watch::Receiver<bool>,
    conn_sem: Arc<tokio::sync::Semaphore>,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut _seat_guard: Option<lattice_runtime::SeatSessionGuard> = None;

    loop {
        // Read until end of HTTP headers (tighten idle timeout under connection pressure to shed Slowloris)
        let hdr_timeout_secs = if conn_sem.available_permits() < 512 { 10 } else { 60 };
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if buf.len() > MAX_HTTP_HEADER_BYTES {
                let _ = write_http_json(&mut stream, 431, "Header Too Large", &json!({"error":"headers too large"}), false).await;
                return Ok(());
            }
            let n = match tokio::time::timeout(std::time::Duration::from_secs(hdr_timeout_secs), stream.read(&mut tmp)).await {
                Ok(Ok(0)) => return Ok(()),
                Ok(Ok(n)) => n,
                _ => return Ok(()),
            };
            buf.extend_from_slice(&tmp[..n]);
        };

        let (http_method, raw_path, content_length, auth_header, seat_header, session_header, close_conn) = {
            let header_str = std::str::from_utf8(&buf[..header_end]).unwrap_or("");
            let mut lines = header_str.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut req_parts = req_line.split_whitespace();
            let method = req_parts.next().unwrap_or("").to_string();
            let path = req_parts.next().unwrap_or("/").to_string();

            let mut cl: usize = 0;
            let mut auth = String::new();
            let mut seat = String::new();
            let mut mcp_sid = String::new();
            let mut close = false;

            for hline in lines {
                if hline.is_empty() {
                    continue;
                }
                if let Some((k, v)) = hline.split_once(':') {
                    let kt = k.trim();
                    let vt = v.trim();
                    if kt.eq_ignore_ascii_case("content-length") {
                        cl = vt.parse::<usize>().unwrap_or(0);
                    } else if kt.eq_ignore_ascii_case("authorization") {
                        auth = vt.to_string();
                    } else if kt.eq_ignore_ascii_case("x-lattice-seat") {
                        seat = vt.to_string();
                    } else if kt.eq_ignore_ascii_case("mcp-session-id") {
                        mcp_sid = vt.to_string();
                    } else if kt.eq_ignore_ascii_case("connection")
                        && vt.eq_ignore_ascii_case("close")
                    {
                        close = true;
                    }
                }
            }
            (method, path, cl, auth, seat, mcp_sid, close)
        };
        let path_only = raw_path.split('?').next().unwrap_or(raw_path.as_str());

        if content_length > MAX_HTTP_BODY_BYTES {
            let _ = write_http_json(&mut stream, 413, "Payload Too Large", &json!({"error":"body too large"}), false).await;
            return Ok(());
        }

        let total_needed = header_end + content_length;
        while buf.len() < total_needed {
            let n = match tokio::time::timeout(std::time::Duration::from_secs(30), stream.read(&mut tmp)).await {
                Ok(Ok(0)) => return Ok(()),
                Ok(Ok(n)) => n,
                _ => return Ok(()),
            };
            buf.extend_from_slice(&tmp[..n]);
        }

        let body_bytes = buf[header_end..total_needed].to_vec();
        if total_needed == buf.len() {
            buf.clear();
        } else {
            buf.drain(..total_needed);
        }

        if http_method == "GET" && path_only == "/mcp/health" {
            write_http_json(
                &mut stream,
                200,
                "OK",
                &json!({ "ok": true, "transport": "streamable-http", "always_on": true }),
                !close_conn,
            )
            .await?;
            if close_conn {
                return Ok(());
            }
            continue;
        }

        // Authenticate Bearer token or query `?token=...` (accepts persistent mcp.token or control.token)
        let provided_token = auth_header
            .strip_prefix("Bearer ")
            .or_else(|| auth_header.strip_prefix("bearer "))
            .map(str::trim)
            .map(String::from)
            .or_else(|| parse_query_param(&raw_path, "token"))
            .unwrap_or_default();
        let token_ok = lattice_ipc::constant_time_eq(
            provided_token.as_bytes(),
            expected_token.as_bytes(),
        ) || lattice_ipc::constant_time_eq(
            provided_token.as_bytes(),
            fallback_control_token.as_bytes(),
        );
        if !token_ok {
            write_http_json(
                &mut stream,
                401,
                "Unauthorized",
                &json!({ "error": "unauthorized MCP bearer token" }),
                false,
            )
            .await?;
            return Ok(());
        }

        // Streamable-HTTP MCP session termination endpoint (`DELETE /mcp`)
        if http_method == "DELETE" && (path_only == "/mcp" || path_only == "/") {
            if !session_header.trim().is_empty() {
                if let Ok(mut map) = state.mcp_session_seats.write() {
                    map.remove(session_header.trim());
                }
                if let Ok(mut claimed) = mcp_session_claimed_seats().write() {
                    claimed.remove(session_header.trim());
                }
            }
            write_http_json(
                &mut stream,
                200,
                "OK",
                &json!({ "ok": true, "terminated": true }),
                !close_conn,
            )
            .await?;
            if close_conn {
                return Ok(());
            }
            continue;
        }

        // Streamable-HTTP SSE server-push endpoint (`GET /mcp?seat=<id>` or `Mcp-Session-Id`)
        if http_method == "GET" && (path_only == "/mcp" || path_only == "/") {
            let sse_seat = parse_query_param(&raw_path, "seat")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!seat_header.trim().is_empty()).then(|| seat_header.trim().to_string()))
                .or_else(|| {
                    (!session_header.trim().is_empty()).then(|| {
                        state
                            .mcp_session_seats
                            .read()
                            .ok()
                            .and_then(|m| m.get(session_header.trim()).cloned())
                            .unwrap_or_else(|| session_header.trim().to_string())
                    })
                });
            let Some(sid) = sse_seat else {
                write_http_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({ "error": "GET /mcp SSE stream requires ?seat=<id>, X-Lattice-Seat, or Mcp-Session-Id" }),
                    false,
                )
                .await?;
                return Ok(());
            };
            return handle_mcp_sse_stream(stream, state, sid, shutdown_rx).await;
        }

        if http_method != "POST" || (path_only != "/mcp" && path_only != "/") {
            write_http_json(
                &mut stream,
                404,
                "Not Found",
                &json!({ "error": "expected POST /mcp, GET /mcp, or GET /mcp/health" }),
                !close_conn,
            )
            .await?;
            if close_conn {
                return Ok(());
            }
            continue;
        }

        let explicit_seat = parse_query_param(&raw_path, "seat")
            .and_then(|s| sanitize_transport_seat(&s))
            .or_else(|| sanitize_transport_seat(&seat_header));
        let mut active_mcp_session = (!session_header.trim().is_empty())
            .then(|| session_header.trim().to_string());
        let mut caller_seat = explicit_seat.clone().or_else(|| {
            active_mcp_session.as_deref().and_then(|sid| {
                state
                    .mcp_session_seats
                    .read()
                    .ok()
                    .and_then(|m| m.get(sid).cloned())
                    .or_else(|| (!sid.starts_with("mcp-")).then(|| sid.to_string()))
            })
        });
        let mcp_mode = parse_query_param(&raw_path, "mode")
            .unwrap_or_else(|| "team".to_string());

        let Ok(req) = serde_json::from_slice::<Value>(&body_bytes) else {
            write_http_json(
                &mut stream,
                400,
                "Bad Request",
                &json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "invalid JSON" } }),
                !close_conn,
            )
            .await?;
            continue;
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        // Mint an `Mcp-Session-Id` on `initialize` for Streamable-HTTP identity persistence across calls
        if method == "initialize" && active_mcp_session.is_none() {
            let new_sid = format!("mcp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            if let Some(ref seat) = caller_seat {
                bind_mcp_session_seat(&state, &new_sid, seat);
            }
            active_mcp_session = Some(new_sid);
        }

        // Collision-free global-install identity binding: when `whoami` is called without `?seat=`,
        // bind to an UNCLAIMED matching pane or mint a unique virtual agent seat so 16+ simultaneous
        // global-install agents (or multiplexed servers like `opencode serve --service` sharing one
        // `Mcp-Session-Id`) NEVER collide or overwrite another agent's name!
        if method == "tools/call" && req["params"]["name"].as_str() == Some("whoami") {
            let claimed = req["params"]["arguments"]
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let need_rebind = caller_seat.is_none()
                || (explicit_seat.is_none()
                    && claimed.is_some_and(|c| {
                        let cur = caller_seat.as_deref().unwrap_or("");
                        let cur_vname = state
                            .virtual_agents
                            .read()
                            .ok()
                            .and_then(|va| va.get(cur).map(|r| r.name.clone()));
                        if let Some(vn) = cur_vname {
                            !vn.eq_ignore_ascii_case(c)
                        } else {
                            let doc_chk = session::load_arc(&state.data_dir);
                            let cur_pname = session::seat_display_names(&doc_chk)
                                .get(cur)
                                .cloned()
                                .unwrap_or_default();
                            !cur_pname.is_empty()
                                && !session::is_generic_pane_name(&cur_pname)
                                && !cur_pname.eq_ignore_ascii_case(c)
                                && !cur_pname
                                    .to_ascii_lowercase()
                                    .ends_with(&format!("-{}", c.to_ascii_lowercase()))
                        }
                    }));
            if need_rebind {
                let doc = session::load_arc(&state.data_dir);
                let default_ws_id = doc
                    .workspaces
                    .first()
                    .map(|w| w.id.clone())
                    .unwrap_or_else(|| "default".to_string());
                let is_seat_bound = |candidate: &str| -> bool {
                    state
                        .mcp_session_seats
                        .read()
                        .ok()
                        .is_some_and(|m| m.values().any(|v| v == candidate))
                };

                let mut resolved_virtual_name: Option<String> = None;
                let resolved = if let Some(c) = claimed {
                    // 1) Check if a real pane matches this claimed name (including `oc-<name>`) AND is not bound to another session
                    if let Some(pane_hit) = session::resolve_target(&doc, c)
                        && !is_seat_bound(&pane_hit.seat_id)
                    {
                        Some(pane_hit.seat_id)
                    } else {
                        // 2) Check if an existing virtual agent with this exact name exists (reconnect!)
                        let existing_virt = state.virtual_agents.read().ok().and_then(|va| {
                            va.values()
                                .find(|r| r.name.eq_ignore_ascii_case(c))
                                .map(|r| r.seat_id.clone())
                        });
                        if let Some(ev) = existing_virt {
                            resolved_virtual_name = Some(c.to_string());
                            Some(ev)
                        } else {
                            // 3) Mint a unique virtual agent seat ID so concurrent global agents never collide!
                            let suffix = active_mcp_session
                                .as_deref()
                                .and_then(|s| s.strip_prefix("mcp-"))
                                .map(|s| &s[..s.len().min(6)])
                                .unwrap_or("s0");
                            let vsid = format!("vseat-{}-{suffix}", clean_virtual_slug(c));
                            resolved_virtual_name = Some(c.to_string());
                            Some(vsid)
                        }
                    }
                } else {
                    // Bare `whoami()` with no `name`: only bind focused pane if nobody else holds it
                    let focused_pane = doc.workspaces.first().and_then(|w| {
                        w.tabs
                            .get(w.active_tab)
                            .or_else(|| w.tabs.first())
                            .and_then(|t| t.panes.get(t.focused).or_else(|| t.panes.first()))
                            .map(|p| p.seat_id.clone())
                    });
                    match focused_pane {
                        Some(fp) if !is_seat_bound(&fp) => Some(fp),
                        _ => {
                            let vsid = active_mcp_session.clone().unwrap_or_else(|| {
                                format!("vseat-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
                            });
                            resolved_virtual_name = Some(vsid.clone());
                            Some(vsid)
                        }
                    }
                };

                if let Some(ref seat) = resolved {
                    caller_seat = Some(seat.clone());
                    if let Some(ref msid) = active_mcp_session {
                        bind_mcp_session_seat(&state, msid, seat);
                    }
                    if let Some(vname) = resolved_virtual_name
                        && let Ok(mut va) = state.virtual_agents.write()
                    {
                        va.insert(
                            seat.clone(),
                            VirtualAgentRecord {
                                seat_id: seat.clone(),
                                name: vname,
                                mcp_session_id: active_mcp_session.clone().unwrap_or_default(),
                                workspace_id: default_ws_id,
                                last_seen_ms: now_epoch_ms(),
                            },
                        );
                    }
                }
            }
        }

        if _seat_guard.is_none()
            && !close_conn
            && let Some(ref sid) = caller_seat
        {
            _seat_guard = Some(state.mailbox_hub.register_mcp_session(sid));
        }

        if method == "notifications/initialized" || id.is_none() {
            let sid_hdr = active_mcp_session
                .as_deref()
                .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
                .unwrap_or_default();
            let head = format!(
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n{sid_hdr}Connection: {}\r\n\r\n",
                if close_conn { "close" } else { "keep-alive" }
            );
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
            if close_conn {
                return Ok(());
            }
            continue;
        }

        let allow_keep_alive = !close_conn && conn_sem.available_permits() > 128;
        let pinned_via_transport = explicit_seat.is_some();
        let shared_session = !pinned_via_transport && is_multiplexed_mcp_session(active_mcp_session.as_deref());
        let reply = handle_mcp_jsonrpc(
            &state,
            caller_seat.as_deref(),
            &mcp_mode,
            pinned_via_transport,
            shared_session,
            id,
            method,
            &req,
        )
        .await;
        write_http_json_with_session(
            &mut stream,
            200,
            "OK",
            &reply,
            allow_keep_alive,
            active_mcp_session.as_deref(),
        )
        .await?;
        if !allow_keep_alive {
            return Ok(());
        }
    }
}

#[cfg(test)]
pub async fn handle_mcp_jsonrpc_for_test(
    state: &DaemonState,
    mcp_mode: &str,
    caller_seat: Option<&str>,
    req: Value,
) -> Value {
    let id = req.get("id").cloned();
    let method = req["method"].as_str().unwrap_or("");
    handle_mcp_jsonrpc(state, caller_seat, mcp_mode, caller_seat.is_some(), false, id, method, &req).await
}

async fn handle_mcp_jsonrpc(
    state: &DaemonState,
    caller_seat: Option<&str>,
    mcp_mode: &str,
    pinned_via_transport: bool,
    shared_session: bool,
    id: Option<Value>,
    method: &str,
    req: &Value,
) -> Value {
    let orch_mode = matches!(mcp_mode.trim().to_ascii_lowercase().as_str(), "orchestrator" | "full");
    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": if orch_mode { "lattice-orchestrator" } else { "team" }, "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Lattice Agent Platform Mental Model:\n\
1. PANE AGENTS (`kind:'pane'`, tools: `pane_open`, `pane_run`, `pane_read`, `pane_close`, `pane_write_file`): Persistent, visible terminal tabs/splits for interactive shells, dev servers, or long-lived human-facing sessions.\n\
2. SEAT AGENTS (`kind:'seat'`, tools: `seat_spawn`, `seat_list`, `seat_status`, `seat_wait`, `seat_read`, `seat_stop`): Headless, task-scoped background AI workers that any Pane Agent acting as a Controller can spin up in parallel (locally or remotely via `machine`, optionally with `workspace_mode:'isolated_worktree'`). Seat agents automatically report results to your inbox (`seat:<role>` lane) and IMMEDIATELY shut down when done — zero tab clutter, zero idle RAM leak. NEVER use `schedule` timers or `sleep` polling loops to monitor Seat Agents: use `seat_wait` (or `seat_spawn(wait=true)` / `wait_for_message`) for instant `<1ms` event-driven wakeup the moment they finish!\n\
3. MESSAGING (`whoami`, `list_teammates`, `send_message`, `reply_message`, `broadcast_message`, `check_inbox`, `inbox_peek`, `wait_for_message`): Unified sub-ms bus across ALL Pane Agents and live Seat Agents (Pane↔Pane, Pane↔Seat, Seat↔Seat, local or `name@machine`). Always call `whoami` + `list_teammates` first; never use `pane_run` to talk to agents.\n\
4. LIVE DAGs (`dag_create`, `dag_batch`, `dag_status`): When asked to create or follow a task DAG, always manage the live DAG via MCP/CLI rather than printing ASCII/Mermaid diagrams."
            }
        }),
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => {
            static TEAM_TOOLS_CACHE: OnceLock<Value> = OnceLock::new();
            static ORCH_TOOLS_CACHE: OnceLock<Value> = OnceLock::new();
            let tools_val = if orch_mode {
                ORCH_TOOLS_CACHE
                    .get_or_init(|| json!({ "tools": orchestrator_mcp_tool_schemas() }))
                    .clone()
            } else {
                TEAM_TOOLS_CACHE
                    .get_or_init(|| json!({ "tools": team_mcp_tool_schemas() }))
                    .clone()
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": tools_val
            })
        }
        "tools/call" => {
            let tool_name = req["params"]["name"].as_str().unwrap_or("");
            let args = req["params"]["arguments"].clone();
            let explicit_as_seat = args
                .get("as_seat")
                .or_else(|| args.get("caller_seat"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|raw| resolve_explicit_caller_seat(state, raw));
            let effective_caller: Option<String> = explicit_as_seat
                .clone()
                .or_else(|| caller_seat.map(String::from));

            // Zero-Value-allocation direct-serialize fast path for `list_teammates`:
            // eliminates 7,600+ BTreeMap allocations per call at 400-agent scale!
            if tool_name == "list_teammates" {
                let list_seat = explicit_as_seat
                    .or_else(|| {
                        args.get("seat_id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|raw| resolve_explicit_caller_seat(state, raw))
                    })
                    .or_else(|| caller_seat.map(String::from));
                let include_self = args
                    .get("include_self")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let scope = args
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "workspace".to_string());
                let workspace_filter = args
                    .get("workspace_id")
                    .or_else(|| args.get("workspace"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let compact_req = args.get("compact").and_then(|v| v.as_bool());
                let text = fast_list_teammates_json(
                    state,
                    list_seat.as_deref(),
                    include_self,
                    &scope,
                    workspace_filter,
                    compact_req,
                );
                return json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": text }]
                    }
                });
            }
            let mut auto_ack_disabled_shared = false;
            let (rpc_method, params) = match tool_name {
                "whoami" => {
                    let seat_for_whoami = explicit_as_seat
                        .or_else(|| {
                            args.get("seat_id")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|raw| resolve_explicit_caller_seat(state, raw))
                        })
                        .or_else(|| caller_seat.map(String::from));
                    (
                        "msg.whoami",
                        json!({
                            "seat_id": seat_for_whoami,
                            "name": args.get("name"),
                            "compact": args.get("compact").and_then(|v| v.as_bool()).unwrap_or(true),
                        }),
                    )
                }
                "send_message" => {
                    let from_arg = args
                        .get("as_seat")
                        .or_else(|| args.get("from_seat"))
                        .or_else(|| args.get("from"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|raw| resolve_explicit_caller_seat(state, raw));
                    let msg_text = coerce_message_text(
                        args.get("message")
                            .or_else(|| args.get("text"))
                            .or_else(|| args.get("body")),
                    );
                    (
                        "msg.send",
                        json!({
                            "from_seat": from_arg.or_else(|| effective_caller.clone()),
                            "to_target": args
                                .get("to")
                                .or_else(|| args.get("target"))
                                .or_else(|| args.get("to_target"))
                                .or_else(|| args.get("recipient")),
                            "text": msg_text,
                            "subject": args.get("subject"),
                            "lane": args.get("lane"),
                            "thread_id": args.get("thread_id").or_else(|| args.get("correlation_id")),
                            "priority": args.get("priority"),
                            "no_reply_needed": args.get("no_reply_needed"),
                            "strict_target": true,
                            "delivery_mode": "mailbox",
                            "wake_agent": true,
                        }),
                    )
                }
                "check_inbox" | "inbox_peek" => {
                    let is_peek = tool_name == "inbox_peek";
                    let unread_only = args.get("unread_only").and_then(|v| v.as_bool()).unwrap_or(true);
                    let strict_identity = args.get("strict_identity").and_then(|v| v.as_bool()).unwrap_or(false);
                    let explicit_seat = args
                        .get("as_seat")
                        .or_else(|| args.get("seat_id"))
                        .or_else(|| args.get("target"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|raw| resolve_explicit_caller_seat(state, raw));
                    if !is_peek && shared_session && !pinned_via_transport && explicit_seat.is_none() {
                        if strict_identity {
                            return json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": true,
                                    "content": [{
                                        "type": "text",
                                        "text": "Shared multiplexed MCP session detected with multiple active agents; pass explicit `as_seat` or `seat_id` (from your whoami result) when strict_identity=true."
                                    }]
                                }
                            });
                        }
                        auto_ack_disabled_shared = true;
                    }
                    let mark_read = if is_peek || auto_ack_disabled_shared {
                        false
                    } else {
                        args.get("mark_read").and_then(|v| v.as_bool()).unwrap_or(true)
                    };
                    let resolved_seat = explicit_seat
                        .or_else(|| caller_seat.map(String::from))
                        .unwrap_or_else(|| fallback_caller_seat(&state.data_dir));
                    (
                        "msg.inbox",
                        json!({
                            "seat_id": resolved_seat,
                            "status": if unread_only { Some("pending") } else { None },
                            "auto_ack": mark_read,
                            "lane": args.get("lane"),
                            "from_seat": args.get("from"),
                            "thread_id": args.get("thread_id"),
                            "limit": args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20),
                        }),
                    )
                }
                "wait_for_message" => {
                    let strict_identity = args.get("strict_identity").and_then(|v| v.as_bool()).unwrap_or(false);
                    let explicit_seat = args
                        .get("as_seat")
                        .or_else(|| args.get("seat_id"))
                        .or_else(|| args.get("target"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|raw| resolve_explicit_caller_seat(state, raw));
                    if shared_session && !pinned_via_transport && explicit_seat.is_none() {
                        if strict_identity {
                            return json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": true,
                                    "content": [{
                                        "type": "text",
                                        "text": "Shared multiplexed MCP session detected; pass explicit `as_seat` or `seat_id` when strict_identity=true."
                                    }]
                                }
                            });
                        }
                        auto_ack_disabled_shared = true;
                    }
                    let mark_read = if auto_ack_disabled_shared {
                        false
                    } else {
                        args.get("mark_read").and_then(|v| v.as_bool()).unwrap_or(true)
                    };
                    let resolved_seat = explicit_seat
                        .or_else(|| caller_seat.map(String::from))
                        .unwrap_or_else(|| fallback_caller_seat(&state.data_dir));
                    (
                        "msg.wait",
                        json!({
                            "seat_id": resolved_seat,
                            "timeout_ms": args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(10_000),
                            "min_messages": args.get("min_messages"),
                            "auto_ack": mark_read,
                            "lane": args.get("lane"),
                            "from_seat": args.get("from"),
                            "thread_id": args.get("thread_id"),
                        }),
                    )
                }
                "reply_message" => {
                    let from_arg = args
                        .get("as_seat")
                        .or_else(|| args.get("from_seat"))
                        .or_else(|| args.get("from"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|raw| resolve_explicit_caller_seat(state, raw));
                    let msg_text = coerce_message_text(args.get("message").or_else(|| args.get("text")));
                    (
                        "msg.reply",
                        json!({
                            "from_seat": from_arg.or_else(|| effective_caller.clone()),
                            "in_reply_to": args.get("msg_id").or_else(|| args.get("in_reply_to")),
                            "text": msg_text,
                            "lane": args.get("lane"),
                            "no_reply_needed": args.get("no_reply_needed"),
                            "delivery_mode": "mailbox",
                            "wake_agent": true,
                        }),
                    )
                }
                "dag_create" => {
                    let mut p = if args.is_object() { args.clone() } else { json!({}) };
                    if p.get("seat_id").is_none()
                        && let Some(ref sid) = effective_caller
                        && let Some(obj) = p.as_object_mut()
                    {
                        obj.insert("seat_id".to_string(), json!(sid));
                    }
                    ("dag.create", p)
                }
                "dag_status" | "dag_update" | "dag_batch" | "dag_inspect" | "dag_export" | "dag_artifact_attach" => {
                    let mut p = if args.is_object() { args.clone() } else { json!({}) };
                    if let Some(obj) = p.as_object_mut() {
                        if let Some(ref sid) = effective_caller {
                            obj.entry("_caller_seat_id".to_string()).or_insert_with(|| json!(sid));
                        }
                        if obj.get("dag_id").is_none()
                            && let Some(n) = obj.get("name").cloned()
                            && tool_name != "dag_artifact_attach"
                        {
                            obj.insert("dag".to_string(), n);
                        }
                    }
                    let rpc = match tool_name {
                        "dag_status" => "dag.status",
                        "dag_update" => "dag.set",
                        "dag_batch" => "dag.batch",
                        "dag_inspect" => "dag.inspect",
                        "dag_export" => "dag.export",
                        _ => "dag.artifact_attach",
                    };
                    (rpc, p)
                }
                "dag_list" => ("dag.list", args.clone()),
                "dag_delete" => ("dag.delete", args.clone()),
                "pane_write_file" | "pane_upload" | "file_sync" => {
                    let mut p = if args.is_object() { args.clone() } else { json!({}) };
                    // Support 1-call machine-to-machine transfer when `local_path` / `source_path` is provided!
                    if let Some(src_path) = p
                        .get("local_path")
                        .or_else(|| p.get("source_path"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                    {
                        match crate::agent_tools::read_local_file_for_sync(&src_path) {
                            Ok((b64, _sha, _bytes)) => {
                                if let Some(obj) = p.as_object_mut() {
                                    obj.insert("content_base64".to_string(), json!(b64));
                                }
                            }
                            Err(e) => {
                                return json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "isError": true, "content": [{ "type": "text", "text": e }] }
                                });
                            }
                        }
                    }
                    ("fs.write_file", p)
                }
                "broadcast_message" | "bubble" => {
                    let mut p = if args.is_object() { args.clone() } else { json!({}) };
                    if let Some(coerced) = coerce_message_text(args.get("message").or_else(|| args.get("text")))
                        && let Some(obj) = p.as_object_mut()
                    {
                        obj.insert("message".to_string(), json!(coerced));
                    }
                    if p.get("from_seat").is_none()
                        && let Some(sid) = caller_seat
                        && let Some(obj) = p.as_object_mut()
                    {
                        obj.insert("from_seat".to_string(), json!(sid));
                    }
                    ("msg.broadcast", p)
                }
                "service_probe" | "http_request" => ("service.probe", args.clone()),
                "code_exec" | "test_run" => ("code.exec", args.clone()),
                "diff_review" => ("code.diff", args.clone()),
                "benchmark_run" => ("benchmark.run", args.clone()),
                "webhook_list" | "webhook_inbox" => ("webhook.list", args.clone()),
                "webhook_status" => ("webhook.status", json!({})),
                "webhook_create" => ("webhook.create", args.clone()),
                "webhook_test" | "webhook_replay" => ("webhook.test", args.clone()),
                "queue_list" => ("queue.list", args.clone()),
                "queue_push" => ("queue.push", args.clone()),
                "queue_pull" => {
                    let mut p = if args.is_object() { args.clone() } else { json!({}) };
                    if p.get("worker_id").is_none()
                        && let Some(sid) = caller_seat
                        && let Some(obj) = p.as_object_mut()
                    {
                        obj.insert("worker_id".to_string(), json!(sid));
                    }
                    ("queue.pull", p)
                }
                "queue_ack" => ("queue.ack", args.clone()),
                "queue_nack" => ("queue.nack", args.clone()),
                "queue_peek" => ("queue.peek", args.clone()),
                "queue_dlq_list" => ("queue.dlq.list", args.clone()),
                "queue_dlq_replay" => ("queue.dlq.replay", args.clone()),
                "pane_open" => (
                    if args.get("machine").and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty()) {
                        "session.pane.open"
                    } else {
                        "session.tab.open"
                    },
                    json!({
                        "workspace_id": args.get("workspace_id").and_then(|v| v.as_str()).unwrap_or(""),
                        "name": args.get("name").and_then(|v| v.as_str()).unwrap_or("helper"),
                        "program": args.get("program").and_then(|v| v.as_str()).unwrap_or("sh"),
                        "machine": args.get("machine"),
                    }),
                ),
                "pane_run" => (
                    "session.pane.run",
                    json!({
                        "target": args.get("target"),
                        "command": args.get("command"),
                        "wait_ms": args.get("wait_ms"),
                        "machine": args.get("machine"),
                    }),
                ),
                "pane_read" => (
                    "session.pane.read",
                    json!({
                        "target": args.get("target"),
                        "source": args.get("source"),
                        "all": args.get("all"),
                        "lines": args.get("lines"),
                        "offset": args.get("offset"),
                        "format": args.get("format"),
                        "logical_lines": args.get("logical_lines"),
                        "strip_chrome": args.get("strip_chrome"),
                        "query": args.get("query").or_else(|| args.get("grep")).or_else(|| args.get("search")),
                        "context_lines": args.get("context_lines"),
                        "machine": args.get("machine"),
                    }),
                ),
                "pane_close" => (
                    "session.pane.close",
                    json!({
                        "target": args.get("target"),
                        "machine": args.get("machine"),
                    }),
                ),
                "seat_spawn" => (
                    "seat.spawn",
                    json!({
                        "role": args.get("role").or_else(|| args.get("name")),
                        "prompt": args.get("prompt").or_else(|| args.get("task")),
                        "parent_seat": args
                            .get("parent_seat")
                            .or_else(|| args.get("as_seat"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .or_else(|| effective_caller.clone()),
                        "harness": args.get("harness"),
                        "model": args.get("model"),
                        "reasoning_effort": args.get("reasoning_effort"),
                        "cwd": args.get("cwd"),
                        "workspace_mode": args.get("workspace_mode"),
                        "timeout_secs": args.get("timeout_secs"),
                        "wait": args.get("wait"),
                        "notify_parent": args.get("notify_parent"),
                        "machine": args.get("machine"),
                    }),
                ),
                "seat_list" => {
                    let mine_only = args
                        .get("mine_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let parent_seat = args
                        .get("parent_seat")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .or_else(|| if mine_only { effective_caller.clone() } else { None });
                    (
                        "seat.list",
                        json!({
                            "run_id": args.get("run_id"),
                            "parent_seat": parent_seat,
                            "include_inactive": args.get("include_inactive").or_else(|| args.get("all")),
                            "machine": args.get("machine"),
                        }),
                    )
                }
                "seat_status" => (
                    "seat.status",
                    json!({
                        "seat_id": args.get("seat_id").or_else(|| args.get("target")).or_else(|| args.get("role")),
                        "machine": args.get("machine"),
                    }),
                ),
                "seat_wait" => (
                    "seat.wait",
                    json!({
                        "seat_id": args.get("seat_id").or_else(|| args.get("target")),
                        "seat_ids": args.get("seat_ids"),
                        "wait_all": args.get("wait_all"),
                        "timeout_ms": args.get("timeout_ms"),
                        "machine": args.get("machine"),
                    }),
                ),
                "seat_read" => (
                    "seat.read",
                    json!({
                        "seat_id": args.get("seat_id").or_else(|| args.get("target")).or_else(|| args.get("role")),
                        "lines": args.get("lines"),
                        "machine": args.get("machine"),
                    }),
                ),
                "seat_stop" => (
                    "seat.stop",
                    json!({
                        "seat_id": args.get("seat_id").or_else(|| args.get("target")).or_else(|| args.get("role")),
                        "reason": args.get("reason"),
                        "machine": args.get("machine"),
                    }),
                ),
                "machines_list" => ("machines.list", json!({})),
                "orchestrator_status" => ("orchestrator.status", json!({})),
                other => {
                    return json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "isError": true, "content": [{ "type": "text", "text": format!("unknown tool: {other}") }] }
                    });
                }
            };

            let mut role = ClientRole::Control;
            let mut auth_role = "cli".to_string();
            let mut client_name = "lattice-mcp-http".to_string();
            let provenance = TransportProvenance::LoopbackToken;
            let resp = dispatch(
                &mut role,
                &mut auth_role,
                &mut client_name,
                0,
                &provenance,
                json!(1),
                rpc_method,
                params,
                state,
            )
            .await;

            if let Some(err) = resp.get("error") {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "isError": true, "content": [{ "type": "text", "text": err.to_string() }] }
                })
            } else {
                let mut res = resp.get("result").cloned().unwrap_or(resp);
                if let Some(obj) = res.as_object_mut() {
                    if tool_name == "whoami" && shared_session && !pinned_via_transport {
                        let sid_str = obj
                            .get("self")
                            .and_then(|s| s.get("seat_id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        obj.insert("multiplexed_session".to_string(), json!(true));
                        obj.insert(
                            "identity_pin_hint".to_string(),
                            json!(format!(
                                "Shared MCP session detected; pass as_seat='{sid_str}' on send_message/check_inbox/list_teammates to pin your identity."
                            )),
                        );
                    }
                    if auto_ack_disabled_shared {
                        obj.insert("auto_ack_disabled_for_shared_session".to_string(), json!(true));
                        obj.insert(
                            "identity_warning".to_string(),
                            json!("Shared MCP session detected without explicit as_seat/seat_id; auto-ack was disabled to avoid acknowledging another teammate's messages. Pass as_seat='<your seat_id>' to read & ack your own inbox."),
                        );
                    }
                }
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": [{ "type": "text", "text": res.to_string() }] }
                })
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") }
        }),
    }
}

#[derive(serde::Serialize)]
struct FastPeerEntry<'a> {
    seat_id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_seat: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<std::borrow::Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    same_workspace: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    program: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alive: Option<bool>,
    online: bool,
    state: &'a str,
    unread_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_mailbox: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<&'a str>,
    is_self: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    virtual_mcp: bool,
}

#[derive(serde::Serialize)]
struct FastPeersPayload<'a> {
    #[serde(rename = "self")]
    self_entry: Option<FastPeerEntry<'a>>,
    peers: &'a [FastPeerEntry<'a>],
    #[serde(skip_serializing_if = "Option::is_none")]
    agents: Option<&'a [FastPeerEntry<'a>]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matches: Option<&'a [FastPeerEntry<'a>]>,
    count: usize,
    total: usize,
    shell_panes_hidden: usize,
    exited_panes_hidden: usize,
    other_workspaces_peers_count: usize,
    machine: &'a str,
}

/// Direct-serialized zero-`Value` zero-clone fast path for `list_teammates` at 400+ agent scale.
fn fast_list_teammates_json(
    state: &DaemonState,
    caller_seat: Option<&str>,
    include_self: bool,
    scope: &str,
    workspace_filter: Option<&str>,
    compact_override: Option<bool>,
) -> String {
    if let Some(sid) = caller_seat {
        state.mailbox_hub.mark_consumer_active(sid);
    }
    let doc = session::load_arc(&state.data_dir);
    let presence_map = state.mailbox_hub.batch_presence_snapshot();
    // Hold shared RwLock readers (concurrent across threads, zero HashMap/Vec cloning!)
    let counts_guard = state
        .pending_msg_counts
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let va_guard = state
        .virtual_agents
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let active_seats_snap = state.engine.active_seats_snapshot();
    let orch_harness_owned = state.orchestrator.harness();
    let compact_mode = compact_override.unwrap_or_else(|| va_guard.len() > 64);

    let caller_ws_id: Option<&str> = workspace_filter
        .and_then(|wf| {
            doc.workspaces
                .iter()
                .find(|w| w.id.eq_ignore_ascii_case(wf) || w.name.eq_ignore_ascii_case(wf))
                .map(|w| w.id.as_str())
        })
        .or_else(|| {
            caller_seat.and_then(|cs| {
                doc.workspaces.iter().find_map(|w| {
                    w.tabs
                        .iter()
                        .any(|t| t.panes.iter().any(|p| p.seat_id.eq_ignore_ascii_case(cs)))
                        .then_some(w.id.as_str())
                })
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
    let now_ms = now_epoch_ms();
    let local_machine = state.local_machine_id.as_str();

    let mut shell_panes_hidden: usize = 0;
    let mut exited_panes_hidden: usize = 0;
    let mut other_workspaces_peers_count: usize = 0;
    let mut self_entry: Option<FastPeerEntry<'_>> = None;
    let mut all_entries: Vec<(bool, FastPeerEntry<'_>)> =
        Vec::with_capacity(all_seat_ids.len() + va_guard.len());
    let mut seen_sids: std::collections::HashSet<&str> =
        std::collections::HashSet::with_capacity(all_seat_ids.len());

    for ws in &doc.workspaces {
        let same_ws = caller_ws_id.is_none_or(|cws| ws.id == cws);
        for tab in &ws.tabs {
            for pane in &tab.panes {
                let is_self = caller_seat.is_some_and(|c| c.eq_ignore_ascii_case(&pane.seat_id));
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
                if !is_self && is_unnamed_shell {
                    if same_ws {
                        shell_panes_hidden += 1;
                    }
                    continue;
                }
                if !is_self && !alive && mcp_online.is_none() {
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
                    && now_ms.saturating_sub(last_out_ms) >= 1_000;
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
                    pane.name.trim()
                } else if !tab.name.trim().is_empty() && tab.name != "1" {
                    tab.name.trim()
                } else {
                    pane.seat_id.as_str()
                };
                let slug = lattice_storage::canonical_seat_slug(&pane.seat_id);
                let unread = counts_guard.get(&slug).copied().unwrap_or(0);
                seen_sids.insert(pane.seat_id.as_str());
                let mk = || FastPeerEntry {
                    seat_id: pane.seat_id.as_str(),
                    name: display_name,
                    kind: Some("pane"),
                    run_id: None,
                    parent_seat: None,
                    target: Some(std::borrow::Cow::Owned(format!("{}:{}:{}", ws.id, tab.id, pane.id))),
                    workspace_id: Some(ws.id.as_str()),
                    same_workspace: Some(same_ws),
                    program: Some(pane.program.as_str()),
                    alive: Some(alive),
                    online,
                    state: status,
                    unread_count: unread,
                    native_mailbox: Some(native_mb),
                    waiting: Some(is_waiting),
                    machine: Some(local_machine),
                    is_self,
                    virtual_mcp: false,
                };
                if is_self {
                    self_entry = Some(mk());
                }
                if include_self || !is_self {
                    all_entries.push((same_ws, mk()));
                }
            }
        }
    }

    for rec in va_guard.values() {
        if !seen_sids.is_empty() && seen_sids.contains(rec.seat_id.as_str()) {
            continue;
        }
        let is_self = caller_seat.is_some_and(|c| c.eq_ignore_ascii_case(&rec.seat_id));
        let (mcp_online, is_waiting, _) = presence_map
            .get(&rec.seat_id)
            .copied()
            .unwrap_or((None, false, true));
        let status = if mcp_online == Some(false) {
            "offline"
        } else if is_waiting {
            "waiting_for_message"
        } else {
            "online"
        };
        let unread = counts_guard.get(&rec.seat_id).copied().unwrap_or(0);
        let same_ws = caller_ws_id.is_none_or(|cws| rec.workspace_id == cws);
        let mk = || {
            if compact_mode {
                FastPeerEntry {
                    seat_id: rec.seat_id.as_str(),
                    name: rec.name.as_str(),
                    kind: Some("virtual_mcp"),
                    run_id: None,
                    parent_seat: None,
                    target: None,
                    workspace_id: None,
                    same_workspace: None,
                    program: None,
                    alive: None,
                    online: status != "offline",
                    state: status,
                    unread_count: unread,
                    native_mailbox: None,
                    waiting: None,
                    machine: None,
                    is_self,
                    virtual_mcp: false,
                }
            } else {
                FastPeerEntry {
                    seat_id: rec.seat_id.as_str(),
                    name: rec.name.as_str(),
                    kind: Some("virtual_mcp"),
                    run_id: None,
                    parent_seat: None,
                    target: Some(std::borrow::Cow::Borrowed(rec.seat_id.as_str())),
                    workspace_id: Some(rec.workspace_id.as_str()),
                    same_workspace: Some(same_ws),
                    program: Some("mcp-agent"),
                    alive: Some(true),
                    online: status != "offline",
                    state: status,
                    unread_count: unread,
                    native_mailbox: Some(true),
                    waiting: Some(is_waiting),
                    machine: Some(local_machine),
                    is_self,
                    virtual_mcp: true,
                }
            }
        };
        if is_self {
            self_entry = Some(mk());
        }
        if include_self || !is_self {
            all_entries.push((same_ws, mk()));
        }
    }

    // Include live active Bundle Seats (lock-free snapshot) for bidirectional Pane <-> Seat discovery
    for seat in &active_seats_snap {
        if !seen_sids.is_empty() && seen_sids.contains(seat.seat_id.as_str()) {
            continue;
        }
        let is_self = caller_seat.is_some_and(|c| c.eq_ignore_ascii_case(&seat.seat_id));
        let pkey = seat.seat_id.trim().to_ascii_lowercase();
        let (_, is_waiting, _) = presence_map
            .get(&pkey)
            .copied()
            .unwrap_or((None, false, true));
        let slug = lattice_storage::canonical_seat_slug(&seat.seat_id);
        let unread = counts_guard.get(&slug).copied().unwrap_or(0);
        let status = if is_waiting {
            "waiting_for_message"
        } else {
            seat.status.as_str()
        };
        let mk = || FastPeerEntry {
            seat_id: seat.seat_id.as_str(),
            name: seat.seat_key(),
            kind: Some("seat"),
            run_id: Some(seat.run_id.as_str()),
            parent_seat: seat.parent_seat.as_deref(),
            target: if compact_mode {
                None
            } else {
                Some(std::borrow::Cow::Borrowed(seat.seat_id.as_str()))
            },
            workspace_id: None,
            same_workspace: if compact_mode { None } else { Some(true) },
            program: if compact_mode { None } else { Some(seat.harness.as_str()) },
            alive: if compact_mode { None } else { Some(true) },
            online: true,
            state: status,
            unread_count: unread,
            native_mailbox: if compact_mode { None } else { Some(true) },
            waiting: if compact_mode { None } else { Some(is_waiting) },
            machine: if compact_mode { None } else { Some(local_machine) },
            is_self,
            virtual_mcp: false,
        };
        if is_self {
            self_entry = Some(mk());
        }
        if include_self || !is_self {
            all_entries.push((true, mk()));
        }
    }
    let orch_sid = "orchestrator:main";
    if !seen_sids.contains(orch_sid) {
        let orch_alive = state.pty.is_alive(orch_sid);
        let (orch_mcp, orch_waiting, orch_native) = presence_map
            .get(orch_sid)
            .copied()
            .unwrap_or((None, false, false));
        let is_self = caller_seat.is_some_and(|c| c.eq_ignore_ascii_case(orch_sid));
        if is_self || orch_alive || orch_native || orch_mcp == Some(true) {
            let slug = lattice_storage::canonical_seat_slug(orch_sid);
            let unread = counts_guard.get(&slug).copied().unwrap_or(0);
            let status = if orch_waiting { "waiting_for_message" } else { "online" };
            let mk = || FastPeerEntry {
                seat_id: orch_sid,
                name: "Orchestrator",
                kind: Some("orchestrator"),
                run_id: None,
                parent_seat: None,
                target: if compact_mode {
                    None
                } else {
                    Some(std::borrow::Cow::Borrowed(orch_sid))
                },
                workspace_id: None,
                same_workspace: if compact_mode { None } else { Some(true) },
                program: if compact_mode {
                    None
                } else {
                    Some(orch_harness_owned.as_str())
                },
                alive: if compact_mode { None } else { Some(orch_alive) },
                online: true,
                state: status,
                unread_count: unread,
                native_mailbox: if compact_mode { None } else { Some(true) },
                waiting: if compact_mode { None } else { Some(orch_waiting) },
                machine: if compact_mode { None } else { Some(local_machine) },
                is_self,
                virtual_mcp: false,
            };
            if is_self {
                self_entry = Some(mk());
            }
            if include_self || !is_self {
                all_entries.push((true, mk()));
            }
        }
    }

    if !compact_mode {
        all_entries.sort_by(|a, b| b.0.cmp(&a.0));
    }
    let has_same_ws_teammates = all_entries.iter().any(|(same, e)| *same && !e.is_self);
    let mut peers: Vec<FastPeerEntry<'_>> = Vec::with_capacity(all_entries.len());
    if scope == "workspace" && caller_ws_id.is_some() && has_same_ws_teammates {
        for (same, e) in all_entries {
            if same {
                peers.push(e);
            } else {
                other_workspaces_peers_count += 1;
            }
        }
    } else {
        peers.extend(all_entries.into_iter().map(|(_, e)| e));
    }

    let total = peers.len();
    let omit_duplicates = compact_override.unwrap_or_else(|| total > 8);
    let payload = FastPeersPayload {
        self_entry,
        peers: &peers,
        agents: if omit_duplicates { None } else { Some(&peers) },
        matches: if omit_duplicates { None } else { Some(&peers) },
        count: total,
        total,
        shell_panes_hidden,
        exited_panes_hidden,
        other_workspaces_peers_count,
        machine: local_machine,
    };
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
}

fn coerce_message_text(v: Option<&Value>) -> Option<String> {
    let val = v?;
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) => Some(s.clone()),
                    Value::Null => None,
                    other => Some(other.to_string()),
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn fallback_caller_seat(data_dir: &std::path::Path) -> String {
    let doc = session::load_arc(data_dir);
    if let Some(ws) = doc.workspaces.last()
        && let Some(tab) = ws.tabs.get(ws.active_tab).or_else(|| ws.tabs.first())
        && let Some(pane) = tab.panes.get(tab.focused).or_else(|| tab.panes.first())
    {
        return pane.seat_id.clone();
    }
    "orchestrator:main".to_string()
}
