mod graph_widget;
mod host;
mod theme;
mod tui;
mod tui_clipboard;
mod tui_config;
mod tui_layout;
mod tui_mesh;
mod tui_render;
mod upload;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Parser, Subcommand};
use lattice_core::PROTOCOL_VERSION;
use lattice_core::validate::SchemaRegistry;
use lattice_ipc::{ControlClient, default_runtime_dir};
use serde_json::{Map, Value, json};

/// Default Lattice port for both sides: the Web UI listens on it, the CLI's
/// host API listens on it, and remote connections forward to it (ADR-0022).
/// 3478 is the STUN/TURN port, which outbound firewalls almost never block.
const DEFAULT_LATTICE_PORT: u16 = 3478;

const LATTICE_CLI_SKILL: &str = include_str!("../../../skills/lattice/SKILL.md");

#[derive(Parser)]
#[command(
    name = "lattice",
    version,
    about = "CLI, TUI, and daemon in one binary. Bare `lattice` auto-starts the daemon and opens the TUI. The Web UI (web/, port 3478) is the browser client of that daemon.",
    after_help = "Daemon:\n  lattice daemon start|stop|status|version\n\nReach this computer from a Web UI:\n  lattice tailcat serve              Daemon + host API + Tailcat; prints a tc... address\n  lattice host start                 Daemon + host API for SSH\n\nAgents (auto-detects you, excludes self):\n  lattice agents | whoami | ask <agent> \"...\" | tell <agent> \"...\" | reply \"...\""
)]
struct Cli {
    /// Runtime directory holding the daemon and session sockets (control.sock, pty.sock, bus.sock)
    #[arg(long, global = true)]
    runtime_dir: Option<PathBuf>,
    /// Explicit Unix socket path override (bus.sock or control.sock; env: LATTICE_BUS_SOCKET / LATTICE_SOCKET)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    /// Named Lattice session/instance (env: LATTICE_SESSION, Herdr-style multi-session binding)
    #[arg(long, global = true)]
    session: Option<String>,
    /// Forward workspace/tab/pane/batch commands to a saved remote SSH or Tailcat machine (by ID or label)
    #[arg(long, global = true)]
    machine: Option<String>,
    /// Daemon data directory (SQLite state, runs, worktrees) used when auto-starting the daemon
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Coding harness to use if auto-starting the daemon (codex | opencode | mock)
    #[arg(long, global = true)]
    orchestrator_harness: Option<String>,
    /// Do not auto-start the bundled daemon when attaching the TUI
    #[arg(long, global = true)]
    no_auto_start: bool,
    /// Pure local TUI mode: start/use ONLY local Unix sockets (zero Tailcat, SSH, or network ports)
    #[arg(long, alias = "local-only", global = true)]
    tui_only: bool,
    /// Print machine-readable JSON
    #[arg(long, global = true)]
    json: bool,
    /// Port this computer's Lattice Web UI / host API listens on. Pass it if you changed the port
    /// in the Web UI (gear menu > Network & ports)
    #[arg(long, global = true, env = "LATTICE_WEB_PORT", default_value_t = DEFAULT_LATTICE_PORT)]
    web_port: u16,
    /// Print the authoritative Lattice Orchestrator agent skill file and exit (Herdr-style)
    #[arg(long)]
    skill: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Attach the detachable interactive Ratatui TUI (Orchestrator Chat + Live 2D Visual Graph)
    Attach,
    /// Interact with the persistent coding-harness Orchestrator Seat (codex / opencode)
    Orchestrator {
        #[command(subcommand)]
        action: OrchestratorAction,
    },
    /// Register the 3 built-in starter Agent Bundles into the local Bundle Registry
    InitExamples,
    /// List all live coding agents across tabs/workspaces (marks you, peers first; --all includes shells)
    #[command(alias = "ls")]
    Agents {
        /// Include plain shell panes in addition to coding harnesses
        #[arg(long, short = 'a')]
        all: bool,
        /// Show only peer agents (exclude your own pane)
        #[arg(long)]
        peers: bool,
        /// Include agents on every connected machine (direct tunnels and hub relays), addressed as m:w:t:p
        #[arg(long, alias = "machines")]
        mesh: bool,
    },
    /// Identify your own Lattice pane and list peer agents you can message
    Whoami,
    /// Fuzzy-find agents/panes by harness, tab name, workspace, cwd, or `other` (auto-excludes self)
    Find {
        /// Optional query (e.g. codex, opencode, claude, grok, other, tab name, or cwd)
        query: Option<String>,
        /// Include plain shell panes
        #[arg(long, short = 'a')]
        all: bool,
        /// Include your own pane in results
        #[arg(long)]
        include_self: bool,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        state: Option<String>,
    },
    /// Send a fast async message to another agent by natural name/harness/tab/target (zero IDs needed)
    #[command(alias = "msg", alias = "send")]
    Tell {
        /// Target agent (e.g. codex, opencode, claude, grok, other, last, tab name, or w1:t2:p3)
        target: String,
        /// Message text to send
        message: String,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_header: bool,
        #[arg(long)]
        no_enter: bool,
    },
    /// Ask another agent & get its clean reply (`lattice ask codex "question"`), or match a Bundle with 1 arg
    Ask {
        /// Target agent (codex, opencode, other, [m:]w:t:p, label@machine...) OR a 1-arg Bundle goal when message is omitted
        target_or_request: String,
        /// Question/prompt to send to the target agent (waits for clean extracted reply)
        message: Option<String>,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        r#match: Option<String>,
        #[arg(long)]
        regex: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long, alias = "timeout-ms", default_value_t = 180000)]
        timeout: u64,
    },
    /// Instant <1ms reply back to whoever last messaged your pane (zero target ID needed)
    Reply {
        /// Reply message text
        message: String,
        /// Optional explicit recipient override (defaults to your last sender)
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        no_header: bool,
    },
    /// Read messages in your pane's inbox (or specify a target; --clear to drain)
    Inbox {
        /// Optional target pane (defaults to your own pane via whoami)
        target: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Read visible screen lines from an agent/pane by label, partial name, harness, or [m:]w:t:p
    #[command(alias = "screen", alias = "peek")]
    Read {
        /// Target agent/pane label, partial name, harness, [m:]w:t:p, or label@machine
        target: String,
        #[arg(long, short = 'n', default_value_t = 60)]
        lines: usize,
    },
    /// Spawn a labeled coding-agent panel (shortcut for `lattice agent open`)
    Spawn {
        /// Coding harness to launch (opencode | codex | claude | grok | agy | sh)
        #[arg(default_value = "opencode")]
        harness: String,
        /// Target workspace ID or name (defaults to your workspace)
        #[arg(long, short = 'w')]
        workspace: Option<String>,
        /// Permanent searchable pane label (e.g. Core-Builder, QA-Sub)
        #[arg(long, short = 'n', alias = "label")]
        name: Option<String>,
        /// Working directory for the spawned agent
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        focus: bool,
        /// Wait until the harness TUI prompt is visibly ready
        #[arg(long)]
        wait_ready: bool,
        /// Rebind an existing live pane with the same --name instead of creating a duplicate
        #[arg(long)]
        reuse: bool,
        /// Preload a premade DAG template onto this agent's DAG on creation (e.g. code-review, feature-build)
        #[arg(long, alias = "dag-template")]
        template: Option<String>,
        #[arg(long, alias = "timeout-ms", default_value_t = 25000)]
        timeout: u64,
    },
    /// Full Herdr-familiar agent command group (list, whoami, find, tell, ask, reply, wait, read, inbox, broadcast, open)
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Ping the running Lattice daemon over control.sock
    Ping,
    /// Display daemon info, enabled adapters, and feature flags
    Info,
    /// Manage Agent Bundles in the local Bundle Registry
    Bundle {
        #[command(subcommand)]
        action: BundleAction,
    },
    /// Manage pinned Bundle Runs and inspect live Bundle Graphs
    Run {
        #[command(subcommand)]
        action: RunAction,
    },
    /// Manage session workspaces (list, get, open/create, rename, move, close, focus; synced live to WebUI)
    #[command(alias = "ws")]
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Manage session tabs (list, get, open/create, rename, move, layout, close, focus; synced live to WebUI)
    Tab {
        #[command(subcommand)]
        action: TabAction,
    },
    /// Control session panes using Herdr-style [m:]w:t:p targeting (open, split, tell, ask, wait, attach, scroll, read, run...)
    Pane {
        #[command(subcommand)]
        action: PaneAction,
    },
    /// Manage local and remote SSH/Tailcat computers & connection recovery
    #[command(alias = "machine")]
    Machines {
        #[command(subcommand)]
        action: MachinesAction,
    },
    /// Upload files (images, PDFs, video, audio, archives, Office docs, code, binaries up to 512 MiB) to local or remote machines
    #[command(alias = "put")]
    Upload {
        /// Local file paths to upload
        files: Vec<String>,
        /// Target filesystem directory on the local or remote machine (uploads via /api/fs/upload)
        #[arg(long, short = 'd')]
        dir: Option<String>,
        /// Target pane (m<id>:w<id>:t<id>:p<id>, label@machine, or w:t:p) to upload into its .lattice/attachments/
        #[arg(long, short = 't')]
        target: Option<String>,
        /// Also inject uploaded attachment paths into --target pane (optionally with --message)
        #[arg(long)]
        attach: bool,
        /// Optional message to send alongside attached files when --attach is set
        #[arg(long, short = 'm')]
        message: Option<String>,
        /// Conflict handling for --dir uploads: rename | overwrite | fail
        #[arg(long, default_value = "rename")]
        conflict: String,
        /// Automatically extract uploaded .zip archives into a subfolder
        #[arg(long)]
        extract_zip: bool,
        /// List all 60+ WebUI-supported file extensions & MIME types and exit
        #[arg(long)]
        list_types: bool,
    },
    /// Download any file from local or remote machine via /api/fs/download
    #[command(alias = "get")]
    Download {
        /// Remote file path (or machine:path via --machine)
        remote_path: String,
        /// Local output file path (defaults to basename in current directory)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
    /// Expose or join Lattice hosts over Tailcat (starts the daemon + host API)
    #[command(alias = "tc", after_help = "On the computer you want to reach:\n  lattice tailcat serve        Daemon + host API on 127.0.0.1:3478 + Tailcat; prints a tc... address\n                               Paste it into the Web UI (Add computer > Tailcat).\n  --port / --web-port          Host API port (default 3478).")]
    Tailcat {
        #[command(subcommand)]
        action: TailcatAction,
    },
    /// Daemon + host API for SSH remotes (Tailcat: `lattice tailcat serve`)
    #[command(after_help = "Starts the daemon (if needed) and the host API on 127.0.0.1:<port> (default 3478).\nSSH remotes forward to that port. Full Web UI is web/ on the same port.\n\n  lattice host start [--port N]\n  lattice host status\n  lattice host stop                 Stops the host API; daemon keeps running")]
    Host {
        #[command(subcommand)]
        action: Option<HostAction>,
    },
    /// Start, stop, status, or version the bundled Lattice daemon
    #[command(disable_help_flag = true)]
    Daemon {
        /// Arguments passed to the daemon, e.g. `start --load-examples`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List live connected WebUI viewers and their active tabs
    #[command(alias = "who")]
    Presence,
    /// Manage enrolled WebUI devices and pairing codes
    Devices {
        #[command(subcommand)]
        action: DevicesAction,
    },
    /// Execute an atomic multi-op batch JSON array over bus.sock ($0.field interpolation)
    Batch {
        /// JSON array of {method, params} ops (or omit to read from stdin)
        ops_json: Option<String>,
    },
    /// Ultra-light 0ms live task DAG (new, add, start, done, fail, skip, note, batch, status, ready, rm)
    Dag {
        #[command(subcommand)]
        action: DagAction,
    },
    /// Idle-gated repeating/staged goal prompts for long-running pane agents (`watch` / `loop`)
    #[command(alias = "loop")]
    Watch {
        #[command(subcommand)]
        action: WatchAction,
    },
    /// Push a top-center notification pill with harness logo into all connected WebUI views
    Notify {
        /// Optional pane target ([m:]w:t:p, 1:2:1, name, seat_id, or 'current')
        target: String,
        /// Notification message body
        message: String,
        /// Semantic kind: done | blocked | error | ended
        #[arg(long, default_value = "done")]
        kind: String,
        #[arg(long)]
        headline: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        harness: Option<String>,
    },
    /// Inspect active Lattice bindings (Unix sockets, TCP bus, Web HTTP/UDS, named session)
    Bindings,
    /// Stream real-time NDJSON session & agent events over bus.sock (0ms polling)
    #[command(alias = "stream")]
    Events,
    /// Persistent NDJSON stdin <-> bus.sock RPC bridge (zero per-call process spawn overhead)
    Rpc {
        #[arg(long)]
        stdio: bool,
    },
    /// Native zero-overhead Rust MCP stdio tool server backed by one persistent bus.sock
    Mcp {
        /// Expose only read-only inspection tools
        #[arg(long)]
        read_only: bool,
        /// Comma-separated allowlist of tool names
        #[arg(long)]
        only: Option<String>,
        /// Comma-separated denylist of tool names
        #[arg(long)]
        exclude: Option<String>,
    },
    /// Manage persistent Seats, transcripts, FTS5 search, and cross-harness swaps
    Seat {
        #[command(subcommand)]
        action: SeatAction,
    },
    /// List and respond to Coordinator escalations (AT-06)
    Escalation {
        #[command(subcommand)]
        action: EscalationAction,
    },
    /// List and resolve approval requests
    Approval {
        #[command(subcommand)]
        action: ApprovalAction,
    },
    /// Query local OTel traces stored in SQLite
    Trace {
        #[command(subcommand)]
        action: TraceAction,
    },
    /// Aggregate token usage, tool calls, and latency metrics across bundles and runs
    Metrics {
        #[arg(long)]
        bundle: Option<String>,
        #[arg(long)]
        run: Option<String>,
    },
    /// Manage opt-in long-term Semantic Memory (global, bundle, or repo lessons & conventions)
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Manage optional cron schedules (e.g., automated Hotwash / Post-Mortem runs)
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Run native local Evaluation & SEC-03 guardrail verification (AT-09)
    Eval {
        #[command(subcommand)]
        action: EvalAction,
    },
    /// Inspect or update persistent Lattice settings (theme, harnesses, default bundle, animation)
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
    /// Manage reusable machine-local inference endpoints (e.g. Ravix, Ollama, custom gateways)
    Endpoint {
        #[command(subcommand)]
        action: EndpointAction,
    },
    /// Manage named coding harness profiles (provider + subscription vs endpoint combo, e.g. codex-ravix)
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
    /// Manage full declarative session state (export/apply workspaces, tabs, panes & panel sizes)
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Print CLI and IPC protocol versions
    Version,
}

#[derive(Subcommand)]
enum SessionAction {
    /// Export the full declarative session state (workspaces, tabs, panes, layouts, panel sizes, UI)
    #[command(alias = "export", alias = "get")]
    State {
        #[arg(long)]
        fresh: bool,
    },
    /// Apply a declarative session JSON file (or `-` for stdin), creating/updating workspaces, tabs, panes & sizes
    Apply {
        /// Path to JSON spec file, or `-` to read JSON from stdin
        file: String,
    },
    /// Set persistent Web UI sidebar width in pixels (180..480)
    Sidebar { width: u16 },
}

#[derive(Subcommand)]
enum EndpointAction {
    /// List registered inference endpoints
    List,
    /// Add or update an inference endpoint (stores api_key_env name only, never raw secrets)
    Add {
        /// Unique endpoint ID (e.g. ravix, ollama)
        id: String,
        /// Base URL of the inference endpoint (e.g. https://ravix.example.com/v1)
        #[arg(long)]
        base_url: String,
        /// Friendly display label
        #[arg(long)]
        label: Option<String>,
        /// Wire API format: responses | chat | anthropic | opencode
        #[arg(long, default_value = "responses")]
        wire_api: String,
        /// Environment variable name holding the API key/token (e.g. RAVIX_API_KEY)
        #[arg(long)]
        api_key_env: Option<String>,
        /// Optional provider prefix (e.g. OpenCode provider name like 'ravix')
        #[arg(long)]
        provider_name: Option<String>,
    },
    /// Delete an unused inference endpoint by ID
    Delete { id: String },
}

#[derive(Subcommand)]
enum HarnessAction {
    /// List all named harness profiles (built-in and custom)
    List,
    /// Add or update a named harness + auth/endpoint profile (e.g. codex-ravix)
    Add {
        /// Custom profile name (e.g. codex-ravix, opencode-ravix, claude-sub)
        name: String,
        /// Underlying coding harness provider: codex | opencode | claude | grok | agy | mock
        #[arg(long)]
        provider: String,
        /// Auth mode: subscription (native login) or endpoint (custom inference endpoint)
        #[arg(long, default_value = "subscription")]
        auth: String,
        /// Registered endpoint ID when --auth=endpoint
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional default model ID for this profile
        #[arg(long)]
        model: Option<String>,
        /// Optional native CLI profile name (e.g. codex -p <native_profile>)
        #[arg(long)]
        native_profile: Option<String>,
        /// Extra CLI flags forwarded to the harness (repeatable)
        #[arg(long = "arg")]
        extra_args: Vec<String>,
    },
    /// Delete a custom named harness profile
    Delete { name: String },
    /// List dynamically discovered models and supported reasoning efforts for a harness profile
    Models {
        /// Profile name (defaults to current orchestrator harness)
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum SettingsAction {
    /// Print current persistent settings
    Get,
    /// Update one or more persistent settings
    Set {
        #[arg(long)]
        theme: Option<String>,
        #[arg(long)]
        orchestrator_harness: Option<String>,
        /// Orchestrator model ID override (use 'default' to inherit profile/CLI default)
        #[arg(long)]
        orchestrator_model: Option<String>,
        /// Orchestrator reasoning effort: default | low | medium | high | xhigh
        #[arg(long)]
        orchestrator_effort: Option<String>,
        #[arg(long)]
        worker_harness: Option<String>,
        #[arg(long)]
        animation: Option<String>,
        #[arg(long)]
        default_bundle: Option<String>,
        #[arg(long)]
        clear_default_bundle: bool,
    },
}

#[derive(Subcommand)]
enum OrchestratorAction {
    /// Inspect Orchestrator Seat status, harness, session ID, and chat messages
    Status,
    /// Send a chat message to the live coding-harness Orchestrator Seat
    Chat { message: String },
    /// Switch the Orchestrator Seat harness (codex | opencode | mock)
    Switch {
        harness: String,
        #[arg(long)]
        no_bootstrap: bool,
    },
    /// Trigger startup priming on the Orchestrator Seat
    Bootstrap,
    /// Restart the live interactive Orchestrator PTY
    Restart {
        #[arg(long, default_value_t = 120)]
        cols: u16,
        #[arg(long, default_value_t = 34)]
        rows: u16,
    },
}

#[derive(Subcommand)]
enum BundleAction {
    /// Validate an Agent Bundle YAML file locally (YAML 1.2 + Draft 2020-12 + graph checks)
    Validate { file: PathBuf },
    /// Register a validated Agent Bundle version in the Bundle Registry
    Register { file: PathBuf },
    /// Import one or more shareable Agent Bundles from a local YAML file, directory, stdin (-), or http(s):// URL
    Import {
        /// File path, directory of *.yaml files, '-' for stdin, or http(s):// URL
        source: String,
        /// Optional display name override after import (single-bundle import)
        #[arg(long)]
        name: Option<String>,
        /// Set the imported bundle as the default bundle (single-bundle import)
        #[arg(long)]
        set_default: bool,
    },
    /// Export a registered Agent Bundle's YAML for sharing (stdout or --out <file>)
    Export {
        bundle_id: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// List registered Agent Bundles (marks the active default bundle)
    List,
    /// Show a specific Agent Bundle definition
    Show {
        bundle_id: String,
        #[arg(long)]
        version: Option<String>,
    },
    /// Rename a registered Agent Bundle's display name
    Rename {
        bundle_id: String,
        new_name: String,
        #[arg(long)]
        version: Option<String>,
    },
    /// Delete a registered Agent Bundle from the local catalog
    Delete {
        bundle_id: String,
        #[arg(long)]
        version: Option<String>,
        /// Cascade-delete any persisted runs referencing this bundle
        #[arg(long)]
        force: bool,
    },
    /// Remove all Agent Bundles from the local catalog
    Clear {
        /// Cascade-delete any persisted runs referencing catalog bundles
        #[arg(long)]
        force: bool,
    },
    /// Set the default Agent Bundle invoked when a task is delegated without specifying a bundle
    SetDefault { bundle_id: String },
    /// Clear the configured default Agent Bundle
    ClearDefault,
    /// Show the currently configured default Agent Bundle
    GetDefault,
}

#[derive(Subcommand)]
enum RunAction {
    /// Start a new pinned Bundle Run (uses the configured default bundle if bundle_id is omitted)
    Start {
        /// Bundle ID to launch (optional when a default bundle is set via `lattice bundle set-default`)
        bundle_id: Option<String>,
        #[arg(long)]
        version: Option<String>,
        #[arg(long = "input")]
        inputs: Vec<String>,
        /// Override adapter harness for this run (mock | codex | opencode)
        #[arg(long)]
        harness: Option<String>,
    },
    /// List recent Bundle Runs
    List {
        #[arg(long, default_value_t = 25)]
        limit: i64,
    },
    /// Get Bundle Run summary
    Get { run_id: String },
    /// Render the Bundle Graph snapshot (nodes, statuses, cycle guard counts)
    Graph { run_id: String },
    /// List persisted artifacts for a Bundle Run
    Artifacts { run_id: String },
    /// Read a persisted artifact by name from a Bundle Run
    ArtifactRead { run_id: String, name: String },
    /// Finish a waiting interactive step and let the Bundle Graph advance along `on_pass`
    FinishStep {
        run_id: String,
        /// Optional step_id (auto-detects active waiting interactive step if omitted)
        step_id: Option<String>,
        /// Optional closing note / takeaway passed to downstream steps
        #[arg(long)]
        note: Option<String>,
    },
    /// Cancel a Bundle Run (cascading to nested child runs)
    Cancel { run_id: String },
    /// Permanently delete a Bundle Run (cancels if active, cascades to child runs)
    Delete { run_id: String },
}

#[derive(Subcommand)]
enum WorkspaceAction {
    /// List all workspaces with IDs, names, and tab/pane counts
    List,
    /// Show detailed metadata for a workspace (ID, position, or name)
    Get { workspace: String },
    /// Open/create a new workspace with an initial tab and pane (defaults cwd to $HOME)
    #[command(alias = "create", alias = "new")]
    Open {
        name: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long, alias = "harness")]
        program: Option<String>,
        /// Permanent searchable pane label for the initial pane
        #[arg(long, alias = "pane-name")]
        label: Option<String>,
        #[arg(long)]
        focus: bool,
        /// Wait until launched coding harness TUI prompt is visibly ready
        #[arg(long)]
        wait_ready: bool,
        #[arg(long, alias = "timeout-ms", default_value_t = 25000)]
        timeout: u64,
        #[arg(long)]
        session: Option<String>,
    },
    /// Rename a workspace (by ID, position, or name)
    Rename { workspace: String, name: String },
    /// Move a workspace up or down
    Move { workspace: String, direction: String },
    /// Close and remove a workspace and its panes
    #[command(alias = "rm", alias = "delete")]
    Close {
        workspace: String,
        /// Force close even if another user is currently viewing this workspace
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Focus a workspace in a specific WebUI session (or --all-viewers)
    Focus {
        workspace: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        all_viewers: bool,
    },
}

#[derive(Subcommand)]
enum TabAction {
    /// List tabs (optionally filtered to one workspace ID or name)
    List {
        workspace: Option<String>,
    },
    /// Show details for a tab target (e.g. w1:t2)
    Get { target: String },
    /// Open/create a new tab in a workspace (defaults to first workspace if omitted)
    #[command(alias = "create", alias = "new")]
    Open {
        /// Workspace ID, 1-based index, or name (positional or --workspace)
        workspace: Option<String>,
        #[arg(long = "workspace", short = 'w')]
        workspace_flag: Option<String>,
        #[arg(long, alias = "label")]
        name: Option<String>,
        #[arg(long, alias = "harness", default_value = "sh")]
        program: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Rename a tab (accepts `<workspace> <tab> <name>` or `<w:t> <name>`)
    Rename {
        workspace_or_target: String,
        tab_or_name: String,
        name: Option<String>,
    },
    /// Move a tab left/right or to another workspace
    Move {
        workspace: String,
        tab: String,
        #[arg(long)]
        direction: Option<String>,
        #[arg(long)]
        to_workspace: Option<String>,
    },
    /// Set tab pane layout (`single`, `split-h`, `split-v`), split node ratio, and persistent panel ratios
    Layout {
        target: String,
        layout: Option<String>,
        /// Target a specific split tree divider ID (e.g. `s`, `s0`, `s1`)
        #[arg(long)]
        split_id: Option<String>,
        /// Split ratio for `--split-id` (0.1..0.9 or 10..90)
        #[arg(long)]
        ratio: Option<f64>,
        /// Comma-separated panel ratios or percentages (e.g. `70,30` or `0.65,0.35`)
        #[arg(long)]
        ratios: Option<String>,
        /// Top horizontal split divider ratio (0.15..0.85 or 15..85)
        #[arg(long)]
        col: Option<f64>,
        /// Bottom horizontal split divider ratio for 4-pane grid
        #[arg(long)]
        col_bottom: Option<f64>,
        /// Vertical row split divider ratio for 3-4 pane grid
        #[arg(long)]
        row: Option<f64>,
    },
    /// Close and remove a tab (accepts `<workspace> <tab>` or `<w:t>`)
    #[command(alias = "rm", alias = "delete")]
    Close {
        workspace_or_target: String,
        tab: Option<String>,
        /// Force close even if another user is currently viewing this tab
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Focus a tab in a specific WebUI session (or --all-viewers)
    Focus {
        target: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        all_viewers: bool,
    },
}

#[derive(Subcommand)]
enum PaneAction {
    /// List all session panes with their [m:]w:t:p target coordinates, live harness, and status
    List,
    /// Show metadata for a pane target (e.g. w1:t1:p1, 1:1:1, name, or pane-1)
    Get { target: String },
    /// Find panes/agents filtered by harness, state, workspace, cwd, or name
    Find {
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        name: Option<String>,
        query: Option<String>,
    },
    /// Open a new pane in a workspace/tab (e.g. codex, opencode, claude, grok, agy, sh)
    #[command(alias = "create", alias = "new")]
    Open {
        /// Optional pane or tab target (e.g. w1:t2 or w1:t2:p3)
        #[arg(long)]
        target: Option<String>,
        #[arg(long, default_value = "")]
        workspace: String,
        #[arg(long, default_value = "")]
        tab: String,
        /// Split direction relative to target pane (`right`, `down`, `left`, `up`)
        #[arg(long, default_value = "right")]
        direction: String,
        /// Optional initial split ratio (0.1..0.9, default 0.5)
        #[arg(long)]
        ratio: Option<f64>,
        #[arg(long, default_value = "sh")]
        program: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Split an existing pane (`right`, `down`, `left`, `up`) with infinite binary nesting
    Split {
        target: String,
        #[arg(long, default_value = "right")]
        direction: String,
        /// Optional initial split ratio (0.1..0.9, default 0.5)
        #[arg(long)]
        ratio: Option<f64>,
        #[arg(long, default_value = "sh")]
        program: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Read visible screen output from a pane target ([m:]w:t:p)
    Read {
        target: String,
        #[arg(long)]
        lines: Option<usize>,
    },
    /// Send a message/prompt to a pane or coding agent (optionally with --attach files)
    Tell {
        target: String,
        message: String,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_enter: bool,
        #[arg(long)]
        expect: Option<String>,
        #[arg(long)]
        if_state: Option<String>,
    },
    /// Send a message to a pane/agent and wait (zero-polling) for match/regex/status/idle
    Ask {
        target: String,
        message: String,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        r#match: Option<String>,
        #[arg(long)]
        regex: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long, alias = "timeout-ms", default_value_t = 30000)]
        timeout: u64,
    },
    /// Wait (zero-polling) for pane output match or agent status transition
    Wait {
        target: String,
        #[arg(long)]
        r#match: Option<String>,
        #[arg(long)]
        regex: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        idle: bool,
        #[arg(long, alias = "timeout-ms", default_value_t = 30000)]
        timeout: u64,
    },
    /// Broadcast a message to a workspace or comma-separated pane targets
    Broadcast {
        dest: String,
        message: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_enter: bool,
    },
    /// Inspect or clear a pane's cross-agent message inbox
    Inbox {
        target: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Upload and attach local image(s)/file(s) into a pane and paste/send them to the TUI or shell
    Attach {
        target: String,
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        submit: bool,
    },
    /// Scroll a pane viewport (`up`, `down`, `top`, `bottom`)
    Scroll {
        target: String,
        #[arg(default_value = "up")]
        direction: String,
        #[arg(long, default_value_t = 3)]
        steps: u32,
    },
    /// Send literal text to a pane target ([m:]w:t:p)
    SendText {
        target: String,
        text: String,
        /// Wrap text in bracketed paste markers (\x1b[200~...\x1b[201~)
        #[arg(long)]
        bracketed: bool,
        #[arg(long)]
        enter: bool,
    },
    /// Send named key presses (Enter, Shift+Enter, Escape, Tab, Up, Down, Ctrl+C, ...) to a pane target ([m:]w:t:p)
    SendKeys {
        target: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Run a command in a pane target (sends text + newline)
    Run { target: String, command: String },
    /// Resize a pane's split border (`--direction left|right|up|down --amount 0.1`), ratio, width/height, or PTY cols/rows
    Resize {
        target: String,
        /// Herdr-style directional border move (`left`, `right`, `up`, `down`)
        #[arg(long)]
        direction: Option<String>,
        /// Border movement amount for `--direction` (0.01..0.5, default 0.05)
        #[arg(long)]
        amount: Option<String>,
        /// Target a specific split divider ID (`s`, `s0`, `s1`, ...)
        #[arg(long)]
        split_id: Option<String>,
        /// Target panel ratio or percentage (e.g. `0.7` or `70%`)
        #[arg(long)]
        ratio: Option<String>,
        /// Target panel width ratio or percentage (e.g. `65%`)
        #[arg(long)]
        width: Option<String>,
        /// Target panel height ratio or percentage (e.g. `60%`)
        #[arg(long)]
        height: Option<String>,
        /// Relative panel adjustment (e.g. `+10%`, `-0.1`)
        #[arg(long, allow_hyphen_values = true)]
        delta: Option<String>,
        /// Axis for `--delta` (`col`/`h` or `row`/`v`)
        #[arg(long)]
        axis: Option<String>,
        /// Optional explicit PTY column count
        #[arg(long)]
        cols: Option<u16>,
        /// Optional explicit PTY row count
        #[arg(long)]
        rows: Option<u16>,
        /// Optional pane lens (`terminal` or `chat`)
        #[arg(long)]
        lens: Option<String>,
    },
    /// Assign a permanent searchable label/name to a pane (or `--clear` to revert to auto harness name)
    Rename {
        target: String,
        name: Option<String>,
        /// Clear the permanent custom name so the pane auto-labels by its live harness
        #[arg(long)]
        clear: bool,
    },
    /// Move a pane left/right within a split or to another workspace
    Move {
        target: String,
        #[arg(long)]
        direction: Option<String>,
        #[arg(long)]
        to_workspace: Option<String>,
        #[arg(long)]
        index: Option<usize>,
    },
    /// Swap two panes by target, or swap with a directional neighbor (`--direction left|right|up|down`)
    Swap {
        target_a: String,
        target_b: Option<String>,
        #[arg(long)]
        direction: Option<String>,
    },
    /// Focus a pane in a specific WebUI session (or --all-viewers)
    Focus {
        target: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        all_viewers: bool,
    },
    /// Toggle/set zoom on a pane (`toggle`, `on`, `off`)
    Zoom {
        target: String,
        #[arg(default_value = "toggle")]
        mode: String,
    },
    /// Clear a pane screen (Ctrl+L)
    Clear { target: String },
    /// Interrupt a pane foreground process (Ctrl+C)
    Interrupt { target: String },
    /// Send a POSIX signal to a pane process
    Kill {
        target: String,
        #[arg(long, default_value = "SIGTERM")]
        signal: String,
    },
    /// Restart a pane in place
    Restart {
        target: String,
        #[arg(long)]
        program: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
    },
    /// Close a pane (and kill its PTY) by [m:]w:t:p target
    #[command(alias = "rm", alias = "delete")]
    Close {
        target: String,
        /// Force close even if another user is currently viewing this pane/tab
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Inspect live agent status (idle|working|blocked|done|error)
    Status { target: Option<String> },
}

#[derive(Subcommand)]
enum AgentAction {
    /// List live coding agents across tabs/workspaces
    #[command(alias = "ls")]
    List {
        #[arg(long, short = 'a')]
        all: bool,
        #[arg(long)]
        peers: bool,
    },
    /// Identify your own pane and list peers
    Whoami,
    /// Fuzzy-find peer agents by harness, tab, workspace, or cwd
    Find {
        query: Option<String>,
        #[arg(long, short = 'a')]
        all: bool,
        #[arg(long)]
        include_self: bool,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long)]
        state: Option<String>,
    },
    /// Send an async message to an agent (auto-stamps sender & reply hint)
    #[command(alias = "msg", alias = "send")]
    Tell {
        target: String,
        message: String,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_header: bool,
        #[arg(long)]
        no_enter: bool,
    },
    /// Ask an agent and return its clean extracted reply (harness-aware + <1ms direct reply bus)
    #[command(alias = "prompt")]
    Ask {
        target: String,
        message: String,
        #[arg(long)]
        attach: Vec<String>,
        #[arg(long)]
        r#match: Option<String>,
        #[arg(long)]
        regex: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long, alias = "timeout-ms", default_value_t = 180000)]
        timeout: u64,
    },
    /// Reply directly back to your last sender (<1ms bus wakeup if sender is waiting in ask)
    Reply {
        message: String,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        no_header: bool,
    },
    /// Wait for an agent to finish work or match output
    Wait {
        target: String,
        #[arg(long)]
        r#match: Option<String>,
        #[arg(long)]
        regex: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        idle: bool,
        #[arg(long, alias = "timeout-ms", default_value_t = 180000)]
        timeout: u64,
    },
    /// Read screen text from an agent pane
    Read {
        target: String,
        #[arg(long)]
        lines: Option<usize>,
    },
    /// Read or clear an agent's inbox (defaults to your own pane)
    Inbox {
        target: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Broadcast a message to all peer agents (`peers`), a workspace, or comma-separated targets
    Broadcast {
        dest: String,
        message: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_header: bool,
    },
    /// Open a new coding-agent tab (opencode, codex, claude, grok, agy, gemini); defaults to caller's workspace & cwd
    #[command(alias = "spawn", alias = "start")]
    Open {
        /// Harness program: opencode | codex | claude | grok | agy | gemini
        harness: String,
        #[arg(long, short = 'w')]
        workspace: Option<String>,
        /// Permanent searchable pane label (e.g. --name Backend-Worker)
        #[arg(long, alias = "label")]
        name: Option<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        wait_ready: bool,
        /// Rebind existing live agent with the same --name instead of spawning a duplicate
        #[arg(long)]
        reuse: bool,
        /// Preload a premade DAG template onto the spawned agent's DAG
        #[arg(long, alias = "dag-template")]
        template: Option<String>,
        #[arg(long, alias = "timeout-ms", default_value_t = 25000)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum MachinesAction {
    /// List local and remote SSH/Tailcat machines with live connection status
    List,
    /// Connect a remote Lattice host via SSH (--ssh user@host) or Tailcat (--tailcat tc...)
    Add {
        /// Display name for this remote host (e.g. ai-server, lab)
        label: String,
        /// SSH target (e.g. user@host)
        #[arg(long, conflicts_with = "tailcat")]
        ssh: Option<String>,
        /// Tailcat address (tc... or DNS name with tailcat= TXT record)
        #[arg(long, alias = "tc", conflicts_with = "ssh")]
        tailcat: Option<String>,
        /// Port the remote computer's Lattice host listens on (what it passed to `lattice tailcat serve --port`)
        #[arg(long, env = "LATTICE_REMOTE_PORT", default_value_t = DEFAULT_LATTICE_PORT)]
        remote_port: u16,
    },
    /// Probe live health and latency for a machine (`local` or remote ID)
    Status {
        #[arg(default_value = "local")]
        id: String,
    },
    /// Trigger an immediate supervised reconnect probe for a remote machine
    Reconnect { id: String },
    /// Rename local or remote machine
    Rename { id: String, label: String },
    /// Remove a remote machine configuration
    #[command(alias = "rm", alias = "delete")]
    Remove { id: String },
    /// Show this machine's mesh identity and every machine reachable for m:w:t:p targeting
    /// (direct SSH/Tailcat tunnels plus machines relayed through a connected hub Web UI)
    #[command(alias = "peers")]
    Mesh,
}

#[derive(Subcommand)]
enum HostAction {
    /// Start the daemon and the host API on 127.0.0.1:<port> in the background (default)
    #[command(alias = "up")]
    Start {
        /// Loopback port the host API listens on, i.e. the port remote Web UIs connect to (default: --web-port, 3478)
        #[arg(long)]
        port: Option<u16>,
        /// Address to bind the host API to (keep loopback; Tailcat reaches it locally)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },
    /// Stop the host API started by `lattice host start` (the daemon keeps running)
    #[command(alias = "down")]
    Stop,
    /// Show whether the daemon and host API are running
    Status {
        /// Host API port to check (default: --web-port, 3478)
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },
}

#[derive(Subcommand)]
enum TailcatAction {
    /// Show live host Tailcat server status, tc... address, and embedded engine version
    Status,
    /// Start the daemon, host API, and Tailcat; print a tc... address for the Web UI
    #[command(alias = "start", alias = "up", alias = "connect", after_help = "Runs in the background (daemon + host API + Tailcat). Address stays the same unless --regenerate.\n\n  lattice tailcat serve                  Default port 3478\n  lattice tailcat serve --port 4000      Web UI uses --remote-port 4000 for this computer\n  lattice tailcat serve --standalone     Foreground (Ctrl-C to stop)\n  lattice tailcat serve --regenerate     New tc... address")]
    Serve {
        /// Rotate the host Tailcat key and generate a fresh tc... address
        #[arg(long)]
        regenerate: bool,
        /// Local Lattice port(s) to expose; remote Web UIs connect to this port (default: --web-port, 3478; comma-separated list with --standalone)
        #[arg(long)]
        port: Option<String>,
        /// Run the Tailcat server in the foreground instead of handing it to the background host
        #[arg(long)]
        standalone: bool,
        /// Tailcat identity key name; the same key keeps the same tc... address across restarts
        #[arg(long, default_value = "lattice")]
        key: String,
        /// Only run the tunnel; do not start the daemon or host API on the exposed port
        #[arg(long)]
        no_host: bool,
    },
    /// Stop this computer's Tailcat tunnel (the host API keeps running; stop it with `lattice host stop`)
    #[command(alias = "down", alias = "disconnect")]
    Stop {
        /// Also delete the saved host Tailcat identity key
        #[arg(long)]
        remove_identity: bool,
    },
    /// Join a remote Lattice host over Tailcat (shorthand for `lattice machines add --tailcat`)
    Join {
        /// Display name for the remote host
        label: String,
        /// Remote host Tailcat address (tc...)
        address: String,
        /// Port the remote computer's Lattice host listens on (what it passed to `lattice tailcat serve --port`)
        #[arg(long, env = "LATTICE_REMOTE_PORT", default_value_t = DEFAULT_LATTICE_PORT)]
        remote_port: u16,
    },
    /// Forward local TCP port(s) to a remote Tailcat address using the native embedded engine
    Forward {
        /// Local bind address (default: 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        /// Remote Tailcat address (tc...)
        address: String,
        /// Port mapping(s) in local:remote form (e.g. 17327:3478)
        #[arg(required = true)]
        mappings: Vec<String>,
    },
    /// Ping a remote Tailcat address natively to verify direct/DERP WireGuard connectivity
    Ping {
        /// Remote Tailcat address (tc...)
        address: String,
        /// Keep pinging until a direct P2P path is established
        #[arg(long)]
        until_direct: bool,
        /// Timeout in milliseconds (default: 10000)
        #[arg(long, default_value_t = 10000)]
        timeout_ms: i64,
    },
    /// Parse a Tailcat address locally into public metadata JSON (no network access)
    Parse {
        /// Tailcat address (tc...)
        address: String,
    },
    /// Generate or rotate a persistent Lattice Tailcat identity key natively
    Genkey {
        /// Key name or path (default: lattice)
        #[arg(long, default_value = "lattice")]
        key: String,
        /// Overwrite an existing key
        #[arg(long)]
        force: bool,
        /// Delete the saved key instead of generating one
        #[arg(long)]
        delete: bool,
    },
}

#[derive(Subcommand)]
enum DevicesAction {
    /// List enrolled devices and active pairing session
    List,
    /// Issue a new single-use 6-digit pairing code
    Pair,
    /// Cancel an active pairing session
    Cancel { id: String },
    /// Rename an enrolled device
    Rename { id: String, label: String },
    /// Revoke an enrolled device immediately
    Revoke { id: String },
}

#[derive(Subcommand)]
enum SeatAction {
    /// List Seats belonging to a Bundle Run
    List { run_id: String },
    /// Show detailed status for a single Seat
    Get { seat_id: String },
    /// Show live tool-call activity for a Seat
    Activity { seat_id: String },
    /// Show transcripts for a Seat
    Transcript { seat_id: String },
    /// Run always-on SQLite FTS5 keyword search across persisted transcripts
    Search {
        query: String,
        #[arg(long)]
        run: Option<String>,
    },
    /// Swap the harness occupying a persistent Seat (AT-04)
    Swap {
        seat_id: String,
        #[arg(long)]
        to: String,
    },
    /// Open or take over a live interactive harness TUI on a Seat
    Takeover {
        seat_id: String,
        #[arg(long, default_value_t = 120)]
        cols: u16,
        #[arg(long, default_value_t = 34)]
        rows: u16,
    },
    /// Spawn a live interactive POSIX PTY shell on a Seat (inspectable via TUI pty.sock)
    Shell {
        seat_id: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Spawn bounded parallel delegate sub-jobs authorized by the calling role's `delegates` config
    Delegate {
        /// Delegate role name declared in the bundle's `roles.<parent>.delegates`
        #[arg(long)]
        role: String,
        /// One or more independent task slices to run in parallel (bounded by `max_parallel`)
        #[arg(long = "task", required = true)]
        tasks: Vec<String>,
        /// Run ID (defaults to LATTICE_RUN_ID when called from a worker Seat)
        #[arg(long)]
        run_id: Option<String>,
        /// Parent Seat ID (defaults to LATTICE_SEAT_ID when called from a worker Seat)
        #[arg(long)]
        seat_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum WatchAction {
    /// Start an idle-gated repeating or multi-step timed goal prompt on a target pane
    Start {
        /// Target pane (label, partial name, harness, [m:]w:t:p, or seat_id; also accepts --target)
        target_pos: Option<String>,
        #[arg(long = "target", short = 't')]
        target: Option<String>,
        /// Optional watch ID ([a-z0-9][a-z0-9_-]{0,31}); defaults to slug of goal/message
        #[arg(long)]
        id: Option<String>,
        /// Repeating prompt message (required unless --step or --message-file is passed)
        #[arg(long, short = 'm')]
        message: Option<String>,
        /// Read message text from file
        #[arg(long)]
        message_file: Option<PathBuf>,
        /// Multi-step staged prompts (repeatable `--step "P1" --step "P2"`)
        #[arg(long = "step")]
        steps: Vec<String>,
        /// Step behavior after final step: once (stop) | hold (repeat last) | cycle (loop)
        #[arg(long, default_value = "once")]
        step_loop: String,
        /// Optional goal header shown on every tick
        #[arg(long, short = 'g')]
        goal: Option<String>,
        /// Read goal text from file
        #[arg(long)]
        goal_file: Option<PathBuf>,
        /// Tick interval (e.g. 30s, 3m, 1h, or bare seconds; default 10m)
        #[arg(long, short = 'i', default_value = "10m")]
        interval: String,
        /// Reactive mode: fire immediately when target agent becomes idle/done (respecting interval cooldown)
        #[arg(long)]
        on_idle: bool,
        /// Deadline duration from start (e.g. 24h)
        #[arg(long)]
        ttl: Option<String>,
        /// Stop after N prompts sent
        #[arg(long)]
        max_ticks: Option<u64>,
        /// Consecutive missing-agent ticks before expiring (default 5)
        #[arg(long, default_value_t = 5)]
        max_misses: u64,
        /// Wait one full interval before first tick
        #[arg(long)]
        no_initial_tick: bool,
        /// Auto-stop watch as soon as the target pane's Lattice DAG reaches 100% done
        #[arg(long)]
        until_dag_done: bool,
        /// Auto-stop watch when target pane screen matches this regex
        #[arg(long)]
        stop_on: Option<String>,
        /// Allow targeting a plain shell pane (default refuses shell-only panes)
        #[arg(long)]
        allow_shell: bool,
        /// Replace an existing running/paused watch with the same ID
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Update a running/paused watch live (no restart)
    Set {
        /// Watch ID (positional or --id)
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'm')]
        message: Option<String>,
        #[arg(long)]
        message_file: Option<PathBuf>,
        #[arg(long, short = 'g')]
        goal: Option<String>,
        #[arg(long)]
        clear_goal: bool,
        #[arg(long, short = 'i')]
        interval: Option<String>,
        #[arg(long)]
        ttl: Option<String>,
        #[arg(long)]
        clear_ttl: bool,
        #[arg(long)]
        max_ticks: Option<u64>,
        #[arg(long)]
        clear_max_ticks: bool,
        #[arg(long, short = 't')]
        target: Option<String>,
        #[arg(long)]
        on_idle: Option<bool>,
        #[arg(long)]
        until_dag_done: Option<bool>,
    },
    /// Pause a watch (or --all) without losing its config
    Pause {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'r')]
        reason: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Resume a paused watch (or --all) immediately
    Resume {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Turn a watch ON (resumes paused or re-arms stopped watch; or --all)
    #[command(alias = "enable")]
    On {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 't')]
        target: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Turn a watch OFF (pauses without losing config; or --all)
    #[command(alias = "disable")]
    Off {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'r')]
        reason: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Toggle a watch ON <-> OFF
    Toggle {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
    },
    /// Global master switch for all timed loops (`on`, `off`, or omit to inspect)
    Global {
        /// Optional state: on | off
        state: Option<String>,
    },
    /// Stop a watch cleanly (target agents call this with --reason evidence when goal is met)
    Stop {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'r')]
        reason: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Trigger one idle-gated tick manually (--force overrides working, never blocked/paused)
    Once {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Inspect one or all watches with live agent state and live DAG summary
    #[command(alias = "ls", alias = "list")]
    Status {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
    },
    /// List all watches AND scheduled kills together
    Jobs,
    /// Show append-only audit event history for a watch
    Logs {
        id_pos: Option<String>,
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'n', default_value_t = 30)]
        lines: usize,
    },
    /// List historical run snapshots
    History {
        #[arg(long = "id")]
        id: Option<String>,
        #[arg(long, short = 'n', default_value_t = 30)]
        limit: usize,
    },
    /// Restart a watch from history (re-applies TTL as a fresh duration)
    Restart {
        /// Run ID or watch ID
        reference: String,
        #[arg(long, short = 't')]
        target: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, short = 'i')]
        interval: Option<String>,
        #[arg(long)]
        ttl: Option<String>,
        #[arg(long)]
        clear_ttl: bool,
        #[arg(long)]
        max_ticks: Option<u64>,
        #[arg(long)]
        clear_max_ticks: bool,
        #[arg(long, short = 'f')]
        force: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// List all workspaces/tabs/panes with targeting hints (--search fuzzy-finds a pane)
    #[command(alias = "list-all")]
    Panes {
        #[arg(long, short = 's')]
        search: Option<String>,
    },
    /// Schedule, list, or cancel safe instance-bound one-shot watch stops
    Kill {
        /// Watch ID, or `list` / `cancel`
        arg1: String,
        /// Optional schedule ID (when arg1 is `cancel`) or duration/timestamp
        arg2: Option<String>,
        #[arg(long = "in")]
        in_dur: Option<String>,
        #[arg(long = "at")]
        at_ts: Option<String>,
        #[arg(long)]
        schedule: Option<String>,
        #[arg(long, short = 'r')]
        reason: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a stopped/expired watch entry from active state
    #[command(alias = "delete")]
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum DagAction {
    /// Set/build an agent's per-pane DAG (`lattice dag set "API" "db:Schema,api>db,qa>api" [-t agent]`)
    #[command(alias = "create", alias = "init", alias = "plan", alias = "set")]
    New {
        /// DAG title
        name: String,
        /// Inline shorthand (`id:Title>dep1+dep2,...`) or JSON array (supports prompt/criteria)
        #[arg(long, short = 'n')]
        nodes: Option<String>,
        /// Optional positional nodes spec when --nodes is omitted
        nodes_pos: Option<String>,
        /// Target agent/pane label, partial name, or [m:]w:t:p (defaults to caller's own pane)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Load a premade DAG template onto an agent's DAG (`code-review`, `feature-build`, `bug-triage`, `security-audit`, `release-verify`)
    #[command(alias = "use")]
    Load {
        /// Template ID (run `lattice dag templates` to list)
        template: String,
        /// Target agent/pane (defaults to self)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
        /// Optional custom title override
        #[arg(long)]
        title: Option<String>,
        /// Merge template nodes onto existing nodes instead of replacing
        #[arg(long)]
        merge: bool,
    },
    /// List available premade & custom DAG templates
    Templates,
    /// Save an agent's current DAG as a reusable premade template
    SaveTemplate {
        /// Template name/ID to save
        name: String,
        /// Source agent/pane (defaults to self)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Clone one agent's DAG tree onto another agent's DAG
    Clone {
        /// Source agent/pane label, partial name, or [m:]w:t:p
        source: String,
        /// Destination agent/pane (defaults to self)
        #[arg(long, short = 't', alias = "to", alias = "for")]
        target: Option<String>,
        /// Keep source pass/fail states instead of resetting nodes to pending
        #[arg(long)]
        keep_state: bool,
    },
    /// Append nodes dynamically to an agent's DAG
    Add {
        /// Inline shorthand (`e:Deploy>d,...`) or JSON array
        nodes: String,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Create a linked rework attempt (`<node>#2`) + optional downstream `--rerun` clones while keeping failure history
    Rework {
        /// Node ID to rework
        node: String,
        /// Optional positional rework reason
        reason_pos: Option<String>,
        /// Reason / defect to fix in the rework attempt
        #[arg(long, short = 'm', alias = "reason")]
        note: Option<String>,
        /// Triggering upstream node (e.g. failing test node)
        #[arg(long)]
        after: Option<String>,
        /// Comma-separated downstream nodes to clone & re-verify after rework (e.g. --rerun tests,verify)
        #[arg(long)]
        rerun: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        criteria: Option<String>,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Mark a DAG node running (aliases: run, claim)
    #[command(alias = "run", alias = "claim")]
    Start {
        node: String,
        #[arg(long, short = 'o')]
        owner: Option<String>,
        #[arg(long, short = 'm', alias = "result")]
        note: Option<String>,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Mark a DAG node passed/done with work/results and return unlocked `ready` nodes (aliases: ok, pass, complete)
    #[command(alias = "ok", alias = "pass", alias = "complete")]
    Done {
        node: String,
        /// Optional positional work/result summary
        result_pos: Option<String>,
        /// Work summary / verification results shown in the node inspector
        #[arg(long, short = 'r', alias = "note", short_alias = 'm')]
        result: Option<String>,
        #[arg(long, short = 'o')]
        owner: Option<String>,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Mark a DAG node failed with error details (alias: err)
    #[command(alias = "err")]
    Fail {
        node: String,
        /// Optional positional failure summary
        result_pos: Option<String>,
        #[arg(long, short = 'r', alias = "note", short_alias = 'm')]
        result: Option<String>,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Mark a DAG node skipped
    Skip {
        node: String,
        #[arg(long, short = 'r', alias = "note", short_alias = 'm')]
        result: Option<String>,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Attach work/results text to a DAG node without changing its state
    Note {
        node: String,
        result: String,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Apply multiple transitions atomically in one call (`done:scope=4 files,start:correctness,start:security`)
    #[command(alias = "b")]
    Batch {
        ops: String,
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Show compact live DAG progress for an agent (aliases: show, get)
    #[command(alias = "show", alias = "get")]
    Status {
        /// Optional target agent/pane (defaults to self)
        target: Option<String>,
        #[arg(long = "target", short = 't', alias = "for")]
        target_flag: Option<String>,
        /// Include full verbose node timestamps/metadata in --json output
        #[arg(long)]
        full: bool,
    },
    /// List all live per-agent DAGs across the fleet (alias: ls)
    #[command(alias = "ls")]
    List,
    /// Print standardized file path (`~/.local/share/lattice/dags/<seat_id>.dag.json`) and schema for an agent's DAG
    Path {
        target: Option<String>,
        #[arg(long = "target", short = 't', alias = "for")]
        target_flag: Option<String>,
    },
    /// List currently unblocked ready node IDs (plus template prompt/criteria with --json)
    Ready {
        target: Option<String>,
        #[arg(long = "target", short = 't', alias = "for")]
        target_flag: Option<String>,
    },
    /// Reset an agent's DAG back to a fresh state (all base steps pending, rework clones removed; pass --empty to wipe completely)
    #[command(alias = "restart")]
    Reset {
        /// Optional target agent/pane (defaults to self)
        target: Option<String>,
        #[arg(long = "target", short = 't', alias = "for")]
        target_flag: Option<String>,
        /// Wipe all nodes/title/template back to a blank empty DAG
        #[arg(long)]
        empty: bool,
    },
    /// Clear an agent's DAG back to empty (or --all to clear all DAGs)
    #[command(alias = "clear", alias = "delete")]
    Rm {
        target: Option<String>,
        #[arg(long = "target", short = 't', alias = "for")]
        target_flag: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum EscalationAction {
    /// List escalations (defaults to pending)
    List {
        #[arg(long)]
        all: bool,
    },
    /// Answer a pending escalation and resume the blocked Seat
    Respond {
        record_id: String,
        answer: String,
        #[arg(long)]
        harness: Option<String>,
    },
}

#[derive(Subcommand)]
enum ApprovalAction {
    /// List approvals (defaults to pending)
    List {
        #[arg(long)]
        all: bool,
    },
    /// Create a pending approval proposal (e.g., Hotwash bundle refinement, SEC-03 checked)
    Create {
        #[arg(long)]
        title: String,
        #[arg(long)]
        bundle: Option<String>,
        #[arg(long, default_value = "")]
        rationale: String,
        #[arg(long, default_value = "")]
        suggestion: String,
        #[arg(long)]
        run: Option<String>,
    },
    /// Approve or reject a pending approval record
    Resolve {
        record_id: String,
        #[arg(long, default_value = "approved")]
        decision: String,
        #[arg(long, default_value = "")]
        note: String,
    },
}

#[derive(Subcommand)]
enum MemoryAction {
    /// List stored semantic memories
    List {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        scope_key: Option<String>,
        /// Memory form: episodic | semantic | procedural
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Hybrid search across semantic memories
    Search {
        query: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        scope_key: Option<String>,
        /// Memory form: episodic | semantic | procedural
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 15)]
        limit: usize,
    },
    /// Add or update (deduplicated) a memory (episodic | semantic | procedural)
    Add {
        /// Scope: global | bundle | repo
        #[arg(long, default_value = "global")]
        scope: String,
        /// Bundle ID or repo path when scope is bundle/repo
        #[arg(long, default_value = "")]
        scope_key: String,
        /// Memory form: episodic | semantic | procedural
        #[arg(long, alias = "category", default_value = "semantic")]
        kind: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        content: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long, default_value_t = 3)]
        importance: i64,
        #[arg(long)]
        pinned: bool,
    },
    /// Pin or unpin a memory so it never expires
    Pin {
        memory_id: String,
        #[arg(long)]
        unpin: bool,
    },
    /// Delete a memory by ID
    Delete { memory_id: String },
    /// Prune expired unpinned memories
    Prune,
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// List configured cron schedules and whether the daemon cron scheduler is enabled
    List,
    /// Add or update a cron schedule (default disabled unless --enable is passed)
    Add {
        /// Friendly schedule name (e.g. "Nightly Hotwash")
        #[arg(long)]
        name: String,
        /// Target bundle ID (e.g. lattice.hotwash)
        #[arg(long, default_value = "lattice.hotwash")]
        bundle: String,
        /// 5-field UTC cron expression (e.g. "0 2 * * *", "0 */6 * * *", or @daily/@hourly)
        #[arg(long)]
        cron: String,
        /// Optional repeatable key=value bundle inputs
        #[arg(long = "input")]
        inputs: Vec<String>,
        /// Optional harness override
        #[arg(long)]
        harness: Option<String>,
        /// Enable this schedule immediately
        #[arg(long)]
        enable: bool,
        /// Also enable the global daemon cron scheduler setting
        #[arg(long)]
        enable_scheduler: bool,
    },
    /// Enable a schedule by ID
    Enable { schedule_id: String },
    /// Disable a schedule by ID
    Disable { schedule_id: String },
    /// Delete a schedule by ID
    Delete { schedule_id: String },
    /// Trigger a schedule immediately (works even when automatic cron is disabled)
    RunNow { schedule_id: String },
}

#[derive(Subcommand)]
enum TraceAction {
    /// List local OTel trace spans
    List {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        bundle: Option<String>,
    },
}

#[derive(Subcommand)]
enum EvalAction {
    /// Run local evaluation on a registered Bundle ID (optionally checking a candidate YAML)
    Run {
        bundle_id: String,
        #[arg(long)]
        candidate: Option<PathBuf>,
        #[arg(long)]
        auto_apply: bool,
    },
}

fn parse_kv_inputs(pairs: &[String]) -> Result<Value, String> {
    let mut map = Map::new();
    for pair in pairs {
        let Some((k, v)) = pair.split_once('=') else {
            return Err(format!("invalid --input '{pair}'; expected key=value"));
        };
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    Ok(Value::Object(map))
}

struct BindContext {
    runtime_dir: PathBuf,
    bus_sock: PathBuf,
    machine: Option<String>,
    /// `--web-port` / LATTICE_WEB_PORT (default 3478)
    web_port: u16,
}

fn resolve_bind_context(cli: &Cli) -> Result<BindContext, Box<dyn std::error::Error>> {
    let env_socket = std::env::var("LATTICE_BUS_SOCKET")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("LATTICE_SOCKET")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .map(PathBuf::from);
    let explicit_socket = cli.socket.clone().or(env_socket);

    let session_name = cli
        .session
        .clone()
        .or_else(|| {
            std::env::var("LATTICE_SESSION")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .filter(|s| s != "default");

    let runtime_dir = if let Some(ref sock) = explicit_socket {
        sock.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(default_runtime_dir)
    } else if let Some(ref rd) = cli.runtime_dir {
        rd.clone()
    } else if let Some(ref sess) = session_name {
        if !sess
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            || sess.len() > 64
        {
            return Err(format!("invalid session name: '{sess}'").into());
        }
        let state_base = std::env::var("XDG_STATE_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()))
                    .join(".local/state")
            });
        state_base.join("lattice/sessions").join(sess).join("run")
    } else if let Ok(test_sess) = std::env::var("LATTICE_TEST_SESSION") {
        if !test_sess.trim().is_empty() && std::env::var("LATTICE_ALLOW_LIVE").as_deref() != Ok("1") {
            let uid = unsafe { libc::geteuid() };
            PathBuf::from(format!("/tmp/lattice-test-{uid}-{test_sess}"))
        } else {
            default_runtime_dir()
        }
    } else {
        default_runtime_dir()
    };

    let bus_sock = explicit_socket.unwrap_or_else(|| runtime_dir.join("bus.sock"));
    Ok(BindContext {
        runtime_dir,
        bus_sock,
        machine: cli.machine.clone(),
        web_port: cli.web_port,
    })
}

fn resolve_target_arg(raw: String) -> String {
    if raw == "current" || raw == "--current" {
        if let Ok(t) = std::env::var("LATTICE_TARGET")
            && !t.trim().is_empty()
        {
            return t;
        }
        if let Ok(s) = std::env::var("LATTICE_SEAT_ID")
            && !s.trim().is_empty()
        {
            return s;
        }
    }
    raw
}

fn is_cannot_close_last_error(resp: &Value) -> bool {
    resp.get("error")
        .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
        .map(|s| s.to_ascii_lowercase().contains("cannot close the last"))
        .unwrap_or(false)
}

fn call_session_rpc_sync_once(
    bind: &BindContext,
    method: &str,
    mut params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    if let Some(obj) = params.as_object_mut() {
        if let Some(ref m) = bind.machine {
            obj.insert("_machine".to_string(), Value::String(m.clone()));
        }
        // Skip getcwd() syscall when an explicit non-self target was passed (saves a syscall per CLI call!)
        let explicit_target = obj
            .get("target")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty() && !s.eq_ignore_ascii_case("self") && !s.eq_ignore_ascii_case("current"))
            .unwrap_or(false);
        if !explicit_target {
            obj.entry("_caller_pid".to_string())
                .or_insert_with(|| Value::from(std::process::id()));
            if let Ok(cwd) = std::env::current_dir() {
                let cwd_str = cwd.to_string_lossy().to_string();
                if !cwd_str.trim().is_empty() {
                    obj.entry("_caller_cwd".to_string())
                        .or_insert_with(|| Value::String(cwd_str));
                }
            }
            if let Ok(seat_id) = std::env::var("LATTICE_SEAT_ID")
                .or_else(|_| std::env::var("LATTICE_TARGET"))
                && !seat_id.trim().is_empty()
            {
                obj.entry("_caller_seat_id".to_string())
                    .or_insert_with(|| Value::String(seat_id));
            }
        }
    }

    // Zero-Tokio-overhead synchronous UDS fast path (<1ms cold CLI startup!)
    if let Ok(mut stream) = UnixStream::connect(&bind.bus_sock) {
        let mut wire = Vec::with_capacity(256);
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        serde_json::to_writer(&mut wire, &req)?;
        wire.push(b'\n');
        stream.write_all(&wire)?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut line = String::with_capacity(256);
        let n = reader.read_line(&mut line)?;
        if n > 0 {
            let parsed: Value = serde_json::from_str(line.trim())?;
            return Ok(parsed);
        }
    }

    // Headless fallback when bus.sock is not running: use lightweight single-thread Tokio -> control.sock
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let mut client = ControlClient::connect_and_auth_cli(&bind.runtime_dir, "cli").await?;
        Ok(client.call(method, params).await?)
    })
}

fn call_session_rpc_sync(
    bind: &BindContext,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let first = call_session_rpc_sync_once(bind, method, params.clone())?;
    if !matches!(
        method,
        "session.workspace.close" | "session.tab.close" | "session.pane.close"
    ) || !is_cannot_close_last_error(&first)
    {
        return Ok(first);
    }

    // Compatibility fallback for older daemons/remote hosts that refuse to close the last
    // workspace/tab/pane: spawn a fresh workspace + pane + shell first, then close the original.
    let opened = call_session_rpc_sync_once(
        bind,
        "session.workspace.open",
        json!({ "name": "shell" }),
    )?;
    let new_ws_id = opened
        .get("result")
        .and_then(|r| r.get("workspace_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut retried = call_session_rpc_sync_once(bind, method, params)?;
    if let Some(res) = retried.get_mut("result").and_then(|v| v.as_object_mut()) {
        res.insert("respawned".to_string(), Value::Bool(true));
        if let Some(id) = new_ws_id {
            res.insert("respawned_workspace_id".to_string(), Value::String(id));
        }
    }
    Ok(retried)
}

fn run_events_stream(bind: &BindContext) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(&bind.bus_sock)?;
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {} });
    let mut wire = serde_json::to_string(&req)?;
    wire.push('\n');
    stream.write_all(wire.as_bytes())?;
    stream.flush()?;
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let line = line?;
        if !line.trim().is_empty() {
            println!("{line}");
        }
    }
    Ok(())
}

fn run_rpc_stdio_bridge(bind: &BindContext) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut write_sock = UnixStream::connect(&bind.bus_sock)?;
    let read_sock = write_sock.try_clone()?;
    let reader_handle = std::thread::spawn(move || {
        let reader = BufReader::new(read_sock);
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        for line in reader.lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
        }
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        write_sock.write_all(line.as_bytes())?;
        write_sock.write_all(b"\n")?;
        write_sock.flush()?;
    }
    let _ = write_sock.shutdown(std::net::Shutdown::Write);
    let _ = reader_handle.join();
    Ok(())
}

fn run_rust_mcp_stdio(
    bind: &BindContext,
    read_only: bool,
    only: Option<String>,
    exclude: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let all_tools: Vec<(&str, &str, bool, Value)> = vec![
        ("lattice_list_panes", "session.pane.list", true, json!({
            "name": "lattice_list_panes",
            "description": "List all Lattice workspaces, tabs, panes, live harnesses, and agent states.",
            "inputSchema": { "type": "object", "properties": {} }
        })),
        ("lattice_find_panes", "session.pane.find", true, json!({
            "name": "lattice_find_panes",
            "description": "Find panes/agents filtered by harness, state, workspace, cwd, or name.",
            "inputSchema": { "type": "object", "properties": {
                "harness": { "type": "string" }, "state": { "type": "string" },
                "workspace": { "type": "string" }, "cwd": { "type": "string" }, "query": { "type": "string" }
            }}
        })),
        ("lattice_read_pane", "session.pane.read", true, json!({
            "name": "lattice_read_pane",
            "description": "Read visible screen text from a pane target ([m:]w:t:p, 1:2:1, seat_id, or agent name).",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "lines": { "type": "number" } }, "required": ["target"] }
        })),
        ("lattice_machines_list", "machines.list", true, json!({
            "name": "lattice_machines_list",
            "description": "List local and remote SSH/Tailcat machines with live connection status.",
            "inputSchema": { "type": "object", "properties": {} }
        })),
        ("lattice_machines_add", "machines.add", false, json!({
            "name": "lattice_machines_add",
            "description": "Connect a remote Lattice host via SSH or Tailcat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "label": { "type": "string" },
                    "mode": { "type": "string", "enum": ["ssh", "tailcat"] },
                    "ssh": { "type": "string" },
                    "tailcat": { "type": "string" },
                    "remote_port": { "type": "number" }
                },
                "required": ["label", "mode"]
            }
        })),
        ("lattice_tailcat_status", "machines.tailcat.status", true, json!({
            "name": "lattice_tailcat_status",
            "description": "Inspect host Tailcat server status and tc... address.",
            "inputSchema": { "type": "object", "properties": {} }
        })),
        ("lattice_tailcat_serve", "machines.tailcat.start", false, json!({
            "name": "lattice_tailcat_serve",
            "description": "Start or rotate the host Tailcat server to expose this Lattice host over WireGuard/DERP.",
            "inputSchema": { "type": "object", "properties": { "regenerate": { "type": "boolean" }, "target_port": { "type": "number" } } }
        })),
        ("lattice_tailcat_stop", "machines.tailcat.stop", false, json!({
            "name": "lattice_tailcat_stop",
            "description": "Stop the host Tailcat server.",
            "inputSchema": { "type": "object", "properties": { "remove_identity": { "type": "boolean" } } }
        })),
        ("lattice_bindings", "bindings.info", true, json!({
            "name": "lattice_bindings",
            "description": "Inspect active Lattice sockets, session name, and HTTP/UDS bindings.",
            "inputSchema": { "type": "object", "properties": {} }
        })),
        ("lattice_tell_pane", "session.pane.tell", false, json!({
            "name": "lattice_tell_pane",
            "description": "Send a message/prompt to a pane or agent.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "submit": { "type": "boolean" } }, "required": ["target", "message"] }
        })),
        ("lattice_ask_pane", "session.pane.ask", false, json!({
            "name": "lattice_ask_pane",
            "description": "Send a message to a pane/agent and wait (zero-polling) for match/regex/idle.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "match": { "type": "string" }, "until": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target", "message"] }
        })),
        ("lattice_wait_pane", "session.pane.wait", true, json!({
            "name": "lattice_wait_pane",
            "description": "Wait (zero-polling) for a pane output pattern or status transition.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "match": { "type": "string" }, "until": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target"] }
        })),
        ("lattice_workspace_open", "session.workspace.open", false, json!({
            "name": "lattice_workspace_open",
            "description": "Open/create a new Lattice workspace.",
            "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "cwd": { "type": "string" }, "program": { "type": "string" } }, "required": ["name"] }
        })),
        ("lattice_tab_open", "session.tab.open", false, json!({
            "name": "lattice_tab_open",
            "description": "Open/create a new tab inside a workspace.",
            "inputSchema": { "type": "object", "properties": { "workspace_id": { "type": "string" }, "name": { "type": "string" }, "program": { "type": "string" } } }
        })),
        ("lattice_pane_split", "session.pane.split", false, json!({
            "name": "lattice_pane_split",
            "description": "Split a pane right or down with a new shell or harness.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "direction": { "type": "string" }, "program": { "type": "string" } }, "required": ["target"] }
        })),
        ("lattice_attach_pane", "session.pane.attach", false, json!({
            "name": "lattice_attach_pane",
            "description": "Upload and attach local image(s)/file(s) into a pane.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "file_paths": { "type": "array", "items": { "type": "string" } }, "message": { "type": "string" } }, "required": ["target", "file_paths"] }
        })),
        ("lattice_scroll_pane", "session.pane.scroll", false, json!({
            "name": "lattice_scroll_pane",
            "description": "Scroll a pane viewport up/down/top/bottom.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "direction": { "type": "string" }, "steps": { "type": "number" } }, "required": ["target", "direction"] }
        })),
        ("lattice_agents", "agent.list", true, json!({
            "name": "lattice_agents",
            "description": "List all live coding agents across tabs/workspaces (marks your own pane, peers first).",
            "inputSchema": { "type": "object", "properties": { "include_shells": { "type": "boolean" }, "peers_only": { "type": "boolean" } } }
        })),
        ("lattice_find", "agent.find", true, json!({
            "name": "lattice_find",
            "description": "Fuzzy-find live agents/panes by partial label, tab, harness, or workspace.",
            "inputSchema": { "type": "object", "properties": { "query": { "type": "string" }, "workspace": { "type": "string" }, "include_shells": { "type": "boolean" } }, "required": ["query"] }
        })),
        ("lattice_workspace_open", "session.workspace.open", false, json!({
            "name": "lattice_workspace_open",
            "description": "Open a new workspace and optionally launch a labeled coding harness.",
            "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "program": { "type": "string" }, "label": { "type": "string" }, "cwd": { "type": "string" }, "wait_ready": { "type": "boolean" } }, "required": ["name"] }
        })),
        ("lattice_agent_open", "agent.open", false, json!({
            "name": "lattice_agent_open",
            "description": "Spawn a new labeled coding-agent panel (opencode|codex|claude|grok|agy), defaulting to caller's workspace & cwd.",
            "inputSchema": { "type": "object", "properties": { "harness": { "type": "string" }, "workspace": { "type": "string" }, "name": { "type": "string" }, "cwd": { "type": "string" }, "wait_ready": { "type": "boolean" } }, "required": ["harness"] }
        })),
        ("lattice_dag_new", "dag.create", false, json!({
            "name": "lattice_dag_new",
            "description": "Create a 0ms live task DAG using compact shorthand (`id:Title>dep1+dep2@Owner,...`).",
            "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "nodes": { "type": "string" }, "workspace": { "type": "string" } }, "required": ["name", "nodes"] }
        })),
        ("lattice_dag_set", "dag.set", false, json!({
            "name": "lattice_dag_set",
            "description": "Transition a DAG node (start|done|fail|skip|note) and return unlocked ready nodes.",
            "inputSchema": { "type": "object", "properties": { "node": { "type": "string" }, "action": { "type": "string" }, "owner": { "type": "string" }, "note": { "type": "string" }, "dag_id": { "type": "string" } }, "required": ["node", "action"] }
        })),
        ("lattice_dag_batch", "dag.batch", false, json!({
            "name": "lattice_dag_batch",
            "description": "Apply multiple DAG node transitions atomically (`done:a,start:b@Core`).",
            "inputSchema": { "type": "object", "properties": { "ops": { "type": "string" }, "dag_id": { "type": "string" } }, "required": ["ops"] }
        })),
        ("lattice_dag_status", "dag.status", true, json!({
            "name": "lattice_dag_status",
            "description": "Show compact live DAG progress & ready nodes.",
            "inputSchema": { "type": "object", "properties": { "dag_id": { "type": "string" } } }
        })),
        ("lattice_whoami", "agent.whoami", true, json!({
            "name": "lattice_whoami",
            "description": "Identify your own Lattice pane and list available peer agents & last sender.",
            "inputSchema": { "type": "object", "properties": {} }
        })),
        ("lattice_agent_ask", "agent.ask", false, json!({
            "name": "lattice_agent_ask",
            "description": "Ask another agent by natural name (codex, opencode, claude, grok, other, tab name, or [m:]w:t:p) and return its clean extracted reply.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target", "message"] }
        })),
        ("lattice_agent_tell", "agent.tell", false, json!({
            "name": "lattice_agent_tell",
            "description": "Send an async message to another agent by natural name (auto-stamps sender & reply hint).",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" } }, "required": ["target", "message"] }
        })),
        ("lattice_agent_reply", "agent.reply", false, json!({
            "name": "lattice_agent_reply",
            "description": "Instant <1ms reply back to whoever last messaged your pane (zero target ID needed).",
            "inputSchema": { "type": "object", "properties": { "message": { "type": "string" }, "to": { "type": "string" } }, "required": ["message"] }
        })),
        ("lattice_notify", "notifications.push", false, json!({
            "name": "lattice_notify",
            "description": "Push a top-center notification pill to all connected WebUI views.",
            "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "kind": { "type": "string" } }, "required": ["message"] }
        })),
        ("lattice_batch", "session.batch", false, json!({
            "name": "lattice_batch",
            "description": "Execute multiple Lattice RPC ops atomically in one sub-ms bus round-trip.",
            "inputSchema": { "type": "object", "properties": { "ops": { "type": "array", "items": { "type": "object" } } }, "required": ["ops"] }
        })),
    ];

    let only_set: Option<HashSet<String>> = only.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
    let exclude_set: HashSet<String> = exclude
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();

    let enabled: Vec<(&str, &str, Value)> = all_tools
        .into_iter()
        .filter(|(name, _, is_ro, _)| {
            if read_only && !is_ro { return false; }
            if let Some(ref allow) = only_set && !allow.contains(*name) { return false; }
            if exclude_set.contains(*name) { return false; }
            true
        })
        .map(|(n, m, _, schema)| (n, m, schema))
        .collect();

    // ONE persistent warm bus.sock connection for the entire MCP server lifetime!
    let mut bus = UnixStream::connect(&bind.bus_sock)?;
    let mut bus_reader = BufReader::new(bus.try_clone()?);
    let mut seq: u64 = 0;

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() { continue; }
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue; };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        if method == "initialize" {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "lattice", "version": env!("CARGO_PKG_VERSION") }
                }
            });
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        }
        if method == "notifications/initialized" { continue; }
        if method == "tools/list" {
            let schemas: Vec<Value> = enabled.iter().map(|(_, _, s)| s.clone()).collect();
            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": schemas } });
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        }
        if method == "tools/call" {
            let tool_name = req["params"]["name"].as_str().unwrap_or("");
            let mut tool_args = req["params"]["arguments"].clone();
            if !tool_args.is_object() { tool_args = json!({}); }
            if let Some(obj) = tool_args.as_object_mut() {
                if let Some(ref m) = bind.machine {
                    obj.insert("_machine".to_string(), Value::String(m.clone()));
                }
                obj.entry("_caller_pid".to_string())
                    .or_insert_with(|| Value::from(std::process::id()));
                if let Ok(cwd) = std::env::current_dir() {
                    let cwd_str = cwd.to_string_lossy().to_string();
                    if !cwd_str.trim().is_empty() {
                        obj.entry("_caller_cwd".to_string())
                            .or_insert_with(|| Value::String(cwd_str));
                    }
                }
            }
            let rpc_method = enabled.iter().find(|(n, _, _)| *n == tool_name).map(|(_, m, _)| *m);
            let reply = match rpc_method {
                Some(m) => {
                    seq += 1;
                    let bus_req = json!({ "jsonrpc": "2.0", "id": seq, "method": m, "params": tool_args });
                    let mut wire = serde_json::to_string(&bus_req)?;
                    wire.push('\n');
                    bus.write_all(wire.as_bytes())?;
                    bus.flush()?;
                    let mut resp_line = String::new();
                    bus_reader.read_line(&mut resp_line)?;
                    let parsed: Value = serde_json::from_str(resp_line.trim()).unwrap_or_else(|_| json!({"error":{"message":"invalid bus reply"}}));
                    if let Some(err) = parsed.get("error") {
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": err.to_string() }] } })
                    } else {
                        let res = parsed.get("result").unwrap_or(&parsed);
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": res.to_string() }] } })
                    }
                }
                None => json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": format!("unknown or disabled tool: {tool_name}") }] } }),
            };
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        }
        if let Some(req_id) = id {
            let reply = json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32601, "message": format!("method not found: {method}") } });
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn format_agent_roster_human(out: &Value) {
    if let Some(self_obj) = out.get("self").filter(|v| v.is_object()) {
        let custom_name = self_obj["name"].as_str().unwrap_or("");
        let name_part = if custom_name.is_empty() {
            String::new()
        } else {
            format!("name=\"{custom_name}\", ")
        };
        println!(
            "YOU: {} ({}{}, tab=\"{}\", ws=\"{}\", {})",
            self_obj["address"].as_str().or_else(|| self_obj["target"].as_str()).unwrap_or(""),
            name_part,
            self_obj["harness"].as_str().unwrap_or(""),
            self_obj["tab_name"].as_str().unwrap_or(""),
            self_obj["workspace_name"].as_str().unwrap_or(""),
            self_obj["state"].as_str().unwrap_or("idle"),
        );
    }
    let list = out
        .get("agents")
        .or_else(|| out.get("matches"))
        .or_else(|| out.get("peers"))
        .and_then(|v| v.as_array());
    let Some(items) = list else {
        println!("{}", serde_json::to_string_pretty(out).unwrap_or_default());
        return;
    };
    if items.is_empty() {
        println!("No matching live agents found. Use `lattice agent open <codex|opencode|claude|grok>` to start one.");
        return;
    }
    println!("{:<24} {:<18} {:<10} {:<14} {:<14} {:<9} {}", "TARGET (m:w:t:p)", "NAME", "HARNESS", "TAB", "WORKSPACE", "STATE", "CWD");
    for item in items {
        let is_self = item["is_self"].as_bool().unwrap_or(false);
        let target = item["address"].as_str().or_else(|| item["target"].as_str()).unwrap_or("");
        let name = item["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("-");
        let harness = item["harness"].as_str().unwrap_or("");
        let tab = item["tab_name"].as_str().unwrap_or("");
        let ws = item["workspace_name"].as_str().unwrap_or("");
        let state = item["state"].as_str().unwrap_or("idle");
        let cwd = item["cwd"].as_str().unwrap_or("");
        let mark = if is_self { " (you)" } else { "" };
        println!("{target:<24} {name:<18} {harness:<10} {tab:<14} {ws:<14} {state:<9} {cwd}{mark}");
    }
    if let Some(machines) = out.get("machines").and_then(|v| v.as_array()) {
        for m in machines.iter().filter(|m| !m["ok"].as_bool().unwrap_or(true)) {
            eprintln!(
                "warning: machine {} unreachable: {}",
                m["name"].as_str().unwrap_or("?"),
                m["error"].as_str().unwrap_or("unknown error")
            );
        }
    }
}

fn print_agent_result(resp: &Value, json_mode: bool, kind: &str) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(err) = resp.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("rpc error");
        if json_mode {
            eprintln!("{}", serde_json::to_string_pretty(resp)?);
        } else {
            eprintln!("error: {msg}");
        }
        return Err(msg.into());
    }
    let out = resp.get("result").unwrap_or(resp);
    if json_mode {
        println!("{}", serde_json::to_string_pretty(out)?);
        return Ok(());
    }
    match kind {
        "list" | "find" => format_agent_roster_human(out),
        "whoami" => {
            if out["in_lattice_pane"].as_bool().unwrap_or(false) {
                format_agent_roster_human(out);
            } else {
                println!("Not running inside a Lattice pane (external CLI caller).");
                if let Some(peers) = out["peers"].as_array() {
                    if !peers.is_empty() {
                        format_agent_roster_human(out);
                    }
                }
            }
            if let Some(last) = out.get("last_sender").filter(|v| v.is_object()) {
                println!(
                    "LAST SENDER: {} ({}) — reply with `lattice reply \"<msg>\"`",
                    last["target"].as_str().unwrap_or(""),
                    last["harness"].as_str().unwrap_or("")
                );
            }
        }
        "tell" => {
            println!(
                "Sent to {} ({}, tab=\"{}\")",
                out["harness"].as_str().unwrap_or("agent"),
                out["target"].as_str().unwrap_or(""),
                out["tab_name"].as_str().unwrap_or("")
            );
        }
        "reply" => {
            let woken = out["woken_waiters"].as_u64().unwrap_or(0);
            let via = out["via"].as_str().unwrap_or("bus");
            println!(
                "Replied to {} (via={via}{})",
                out["target"].as_str().unwrap_or("sender"),
                if woken > 0 { ", instant ask wakeup" } else { "" }
            );
        }
        "ask" => {
            let target = out["target"].as_str().unwrap_or("");
            let harness = out["harness"].as_str().unwrap_or("agent");
            let dur_ms = out["duration_ms"].as_u64().unwrap_or(0);
            let reason = out["reason"].as_str().unwrap_or("idle");
            let reply = out["reply"].as_str().unwrap_or("").trim();
            println!("[{harness} {target} · {:.1}s · {reason}]", (dur_ms as f64) / 1000.0);
            if !reply.is_empty() {
                println!("{reply}");
            } else {
                println!("(no text diff captured; use `lattice agent read {target}` to inspect full screen)");
            }
        }
        "inbox" => {
            if let Some(msgs) = out["messages"].as_array() {
                if msgs.is_empty() {
                    println!("Inbox empty ({}).", out["target"].as_str().unwrap_or("self"));
                } else {
                    for m in msgs {
                        println!(
                            "[{}] {}: {}",
                            m["ts"].as_str().unwrap_or(""),
                            m["from"].as_str().unwrap_or("agent"),
                            m["message"].as_str().unwrap_or("")
                        );
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(out)?);
            }
        }
        "read" => {
            println!("{}", out["text"].as_str().unwrap_or(""));
        }
        _ => {
            println!("{}", serde_json::to_string_pretty(out)?);
        }
    }
    Ok(())
}

/// Stream one or more local files into `<target pane cwd>/.lattice/attachments/` via
/// the WebUI's chunked binary upload API (supports all 60+ WebUI file types up to 512 MiB
/// across both local AND remote machines), then inject formatted attachment paths into the pane.
/// Falls back cleanly to direct `bus.sock` `session.pane.attach` if the web socket is unavailable.
fn attach_files_chunked_or_bus(
    bind: &BindContext,
    target: &str,
    files: &[String],
    message: Option<&str>,
    mode: &str,
    submit: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (target_machine, bare_target) = upload::split_target_machine(target);
    let eff_machine = bind.machine.as_deref().or(target_machine.as_deref());

    let api_prefix_res =
        upload::resolve_machine_api_prefix(&bind.runtime_dir, bind.web_port, eff_machine);
    if let Ok(api_prefix) = api_prefix_res {
        let mut uploaded = Vec::with_capacity(files.len());
        let mut all_ok = true;
        for fp in files {
            match upload::upload_attachment_chunked(
                &bind.runtime_dir,
                bind.web_port,
                &api_prefix,
                Some(bare_target.as_str()),
                None,
                Path::new(fp),
                false,
            ) {
                Ok(saved) => uploaded.push(saved),
                Err(err) => {
                    if eff_machine.is_some() {
                        return Err(format!("remote upload failed for '{fp}': {err}").into());
                    }
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok && !uploaded.is_empty() {
            let mut params = json!({
                "target": bare_target,
                "saved_paths": uploaded,
                "message": message.unwrap_or(""),
                "mode": mode,
                "submit": submit,
            });
            if let Some(m) = eff_machine {
                params["_machine"] = Value::String(m.to_string());
            }
            return call_session_rpc_sync(bind, "session.pane.attach", params);
        }
    }

    // Fallback: direct local bus.sock attach
    let mut params = json!({
        "target": target,
        "file_paths": files,
        "message": message.unwrap_or(""),
        "mode": mode,
        "submit": submit,
    });
    if let Some(m) = eff_machine {
        params["_machine"] = Value::String(m.to_string());
    }
    call_session_rpc_sync(bind, "session.pane.attach", params)
}

fn try_run_fast_bus_command(
    bind: &BindContext,
    command: &Commands,
    json_mode: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    match command {
        Commands::Agents { all, peers, mesh } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.list",
                json!({ "include_shells": all, "peers_only": peers, "mesh": mesh }),
            )?;
            print_agent_result(&resp, json_mode, "list")?;
            return Ok(true);
        }
        Commands::Whoami => {
            let resp = call_session_rpc_sync(bind, "agent.whoami", json!({}))?;
            print_agent_result(&resp, json_mode, "whoami")?;
            return Ok(true);
        }
        Commands::Find { query, all, include_self, workspace, state } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.find",
                json!({
                    "query": query,
                    "include_shells": all,
                    "include_self": include_self,
                    "workspace": workspace,
                    "state": state,
                }),
            )?;
            print_agent_result(&resp, json_mode, "find")?;
            return Ok(true);
        }
        Commands::Tell { target, message, attach, from, raw, no_header, no_enter } => {
            let t = resolve_target_arg(target.clone());
            let resp = if !attach.is_empty() {
                attach_files_chunked_or_bus(bind, &t, attach, Some(message.as_str()), "chat", !no_enter)?
            } else {
                call_session_rpc_sync(bind, "agent.tell", json!({
                    "target": t,
                    "message": message,
                    "from": from,
                    "raw": raw,
                    "no_header": no_header,
                    "submit": !no_enter
                }))?
            };
            print_agent_result(&resp, json_mode, "tell")?;
            return Ok(true);
        }
        Commands::Ask { target_or_request, message, attach, r#match, regex, until, raw, timeout } => {
            let Some(msg) = message else {
                return Ok(false); // 1-arg form falls through to Bundle Orchestrator matcher
            };
            let t = resolve_target_arg(target_or_request.clone());
            let resp = if !attach.is_empty() {
                let _ = attach_files_chunked_or_bus(bind, &t, attach, Some(msg.as_str()), "chat", true)?;
                call_session_rpc_sync(bind, "agent.wait", json!({
                    "target": t,
                    "match": r#match,
                    "regex": regex,
                    "until": until,
                    "idle": r#match.is_none() && regex.is_none() && until.is_none(),
                    "timeout_ms": timeout
                }))?
            } else {
                call_session_rpc_sync(bind, "agent.ask", json!({
                    "target": t,
                    "message": msg,
                    "match": r#match,
                    "regex": regex,
                    "until": until,
                    "raw": raw,
                    "timeout_ms": timeout
                }))?
            };
            print_agent_result(&resp, json_mode, "ask")?;
            return Ok(true);
        }
        Commands::Upload {
            files,
            dir,
            target,
            attach,
            message,
            conflict,
            extract_zip,
            list_types,
        } => {
            if *list_types {
                if json_mode {
                    let entries: Vec<Value> = upload::SUPPORTED_TYPES
                        .iter()
                        .map(|(ext, mime)| json!({ "ext": ext, "mime": mime }))
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&json!({
                        "max_bytes": upload::MAX_ATTACHMENT_BYTES,
                        "passthrough_unknown_binary": true,
                        "count": entries.len(),
                        "types": entries,
                    }))?);
                } else {
                    println!(
                        "Supported WebUI/CLI file types ({} explicit MIME mappings + lossless binary passthrough up to {} MiB):",
                        upload::SUPPORTED_TYPES.len(),
                        upload::MAX_ATTACHMENT_BYTES / (1024 * 1024)
                    );
                    for (ext, mime) in upload::SUPPORTED_TYPES {
                        println!("  .{ext:<10} {mime}");
                    }
                }
                return Ok(true);
            }
            if files.is_empty() {
                return Err("provide at least one file path (or pass --list-types)".into());
            }
            let (target_machine, bare_target) = target
                .as_deref()
                .map(|t| upload::split_target_machine(&resolve_target_arg(t.to_string())))
                .unwrap_or((None, String::new()));
            let eff_machine = bind.machine.as_deref().or(target_machine.as_deref());
            let api_prefix =
                upload::resolve_machine_api_prefix(&bind.runtime_dir, bind.web_port, eff_machine)?;
            let mut uploaded = Vec::new();
            let t0 = std::time::Instant::now();
            let mut total_bytes: u64 = 0;

            for fp in files {
                let p = Path::new(fp);
                let sz = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                let res = if let Some(d) = dir {
                    upload::upload_fs_chunked(
                        &bind.runtime_dir,
                        bind.web_port,
                        &api_prefix,
                        d,
                        p,
                        conflict,
                        *extract_zip,
                    )?
                } else {
                    let t_opt = if bare_target.is_empty() {
                        None
                    } else {
                        Some(bare_target.as_str())
                    };
                    let cwd_fallback = if t_opt.is_none() {
                        std::env::current_dir()
                            .ok()
                            .map(|c| c.to_string_lossy().to_string())
                    } else {
                        None
                    };
                    upload::upload_attachment_chunked(
                        &bind.runtime_dir,
                        bind.web_port,
                        &api_prefix,
                        t_opt,
                        cwd_fallback.as_deref(),
                        p,
                        *extract_zip,
                    )?
                };
                total_bytes += res["bytes"].as_u64().unwrap_or(sz);
                uploaded.push(res);
            }

            let elapsed_ms = t0.elapsed().as_millis().max(1);
            let mb_per_sec = (total_bytes as f64 / (1024.0 * 1024.0)) / (elapsed_ms as f64 / 1000.0);

            let mut attach_resp = Value::Null;
            if *attach {
                let Some(raw_target) = target else {
                    return Err("--attach requires --target <m:w:t:p>".into());
                };
                let saved_paths: Vec<Value> = uploaded.clone();
                let mut rpc_params = json!({
                    "target": resolve_target_arg(raw_target.clone()),
                    "saved_paths": saved_paths,
                    "message": message.clone().unwrap_or_default(),
                    "mode": if message.as_ref().is_some_and(|m| !m.trim().is_empty()) { "chat" } else { "terminal" },
                    "submit": message.as_ref().is_some_and(|m| !m.trim().is_empty()),
                });
                if let Some(m) = eff_machine {
                    rpc_params["_machine"] = Value::String(m.to_string());
                }
                attach_resp = call_session_rpc_sync(bind, "session.pane.attach", rpc_params)?;
            }

            let out = json!({
                "ok": true,
                "machine": eff_machine.unwrap_or("local"),
                "count": uploaded.len(),
                "total_bytes": total_bytes,
                "elapsed_ms": elapsed_ms,
                "mb_per_sec": (mb_per_sec * 100.0).round() / 100.0,
                "files": uploaded,
                "attached": attach_resp,
            });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Uploaded {} file(s) ({} bytes in {}ms, {:.2} MB/s) -> {}",
                    out["count"],
                    total_bytes,
                    elapsed_ms,
                    mb_per_sec,
                    eff_machine.unwrap_or("local")
                );
                if let Some(arr) = out["files"].as_array() {
                    for f in arr {
                        println!(
                            "  {} ({} bytes, {})",
                            f["path"].as_str().unwrap_or("?"),
                            f["bytes"].as_u64().unwrap_or(0),
                            f["content_type"].as_str().unwrap_or("application/octet-stream")
                        );
                    }
                }
            }
            return Ok(true);
        }
        Commands::Download { remote_path, output } => {
            let api_prefix = upload::resolve_machine_api_prefix(
                &bind.runtime_dir,
                bind.web_port,
                bind.machine.as_deref(),
            )?;
            let dest = output.clone().unwrap_or_else(|| {
                Path::new(remote_path)
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("downloaded.bin"))
            });
            let t0 = std::time::Instant::now();
            let mut res = upload::download_fs_file(
                &bind.runtime_dir,
                bind.web_port,
                &api_prefix,
                remote_path,
                &dest,
            )?;
            let elapsed_ms = t0.elapsed().as_millis().max(1);
            res["elapsed_ms"] = json!(elapsed_ms);
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Downloaded {} -> {} ({} bytes in {}ms)",
                    remote_path,
                    dest.display(),
                    res["bytes"].as_u64().unwrap_or(0),
                    elapsed_ms
                );
            }
            return Ok(true);
        }
        Commands::Reply { message, to, no_header } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.reply",
                json!({ "message": message, "to": to, "no_header": no_header }),
            )?;
            print_agent_result(&resp, json_mode, "reply")?;
            return Ok(true);
        }
        Commands::Inbox { target, clear } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.inbox",
                json!({ "target": target.clone().map(resolve_target_arg), "clear": clear }),
            )?;
            print_agent_result(&resp, json_mode, "inbox")?;
            return Ok(true);
        }
        Commands::Read { target, lines } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.read",
                json!({ "target": resolve_target_arg(target.clone()), "lines": lines }),
            )?;
            print_agent_result(&resp, json_mode, "read")?;
            return Ok(true);
        }
        Commands::Spawn { harness, workspace, name, cwd, focus, wait_ready, reuse, template, timeout } => {
            let resp = call_session_rpc_sync(
                bind,
                "agent.open",
                json!({
                    "harness": harness,
                    "workspace": workspace,
                    "name": name,
                    "cwd": cwd,
                    "focus": focus,
                    "wait_ready": wait_ready,
                    "reuse": reuse,
                    "template": template,
                    "timeout_ms": timeout
                }),
            )?;
            print_agent_result(&resp, json_mode, "json")?;
            return Ok(true);
        }
        Commands::Agent { action } => {
            let (resp, kind) = match action {
                AgentAction::List { all, peers } => (
                    call_session_rpc_sync(bind, "agent.list", json!({ "include_shells": all, "peers_only": peers }))?,
                    "list",
                ),
                AgentAction::Whoami => (call_session_rpc_sync(bind, "agent.whoami", json!({}))?, "whoami"),
                AgentAction::Find { query, all, include_self, workspace, state } => (
                    call_session_rpc_sync(bind, "agent.find", json!({
                        "query": query,
                        "include_shells": all,
                        "include_self": include_self,
                        "workspace": workspace,
                        "state": state,
                    }))?,
                    "find",
                ),
                AgentAction::Tell { target, message, attach, from, raw, no_header, no_enter } => {
                    let t = resolve_target_arg(target.clone());
                    let r = if !attach.is_empty() {
                        attach_files_chunked_or_bus(bind, &t, attach, Some(message.as_str()), "chat", !no_enter)?
                    } else {
                        call_session_rpc_sync(bind, "agent.tell", json!({ "target": t, "message": message, "from": from, "raw": raw, "no_header": no_header, "submit": !no_enter }))?
                    };
                    (r, "tell")
                }
                AgentAction::Ask { target, message, attach, r#match, regex, until, raw, timeout } => {
                    let t = resolve_target_arg(target.clone());
                    let r = if !attach.is_empty() {
                        let _ = attach_files_chunked_or_bus(bind, &t, attach, Some(message.as_str()), "chat", true)?;
                        call_session_rpc_sync(bind, "agent.wait", json!({ "target": t, "match": r#match, "regex": regex, "until": until, "idle": r#match.is_none() && regex.is_none() && until.is_none(), "timeout_ms": timeout }))?
                    } else {
                        call_session_rpc_sync(bind, "agent.ask", json!({ "target": t, "message": message, "match": r#match, "regex": regex, "until": until, "raw": raw, "timeout_ms": timeout }))?
                    };
                    (r, "ask")
                }
                AgentAction::Reply { message, to, no_header } => (
                    call_session_rpc_sync(bind, "agent.reply", json!({ "message": message, "to": to, "no_header": no_header }))?,
                    "reply",
                ),
                AgentAction::Wait { target, r#match, regex, until, idle, timeout } => (
                    call_session_rpc_sync(bind, "agent.wait", json!({ "target": resolve_target_arg(target.clone()), "match": r#match, "regex": regex, "until": until, "idle": idle, "timeout_ms": timeout }))?,
                    "ask",
                ),
                AgentAction::Read { target, lines } => (
                    call_session_rpc_sync(bind, "agent.read", json!({ "target": resolve_target_arg(target.clone()), "lines": lines }))?,
                    "read",
                ),
                AgentAction::Inbox { target, clear } => (
                    call_session_rpc_sync(bind, "agent.inbox", json!({ "target": target.clone().map(resolve_target_arg), "clear": clear }))?,
                    "inbox",
                ),
                AgentAction::Broadcast { dest, message, from, raw, no_header } => {
                    let is_list = dest.contains(',') || dest.contains(':');
                    let params = if is_list {
                        let targets: Vec<String> = dest.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                        json!({ "targets": targets, "message": message, "from": from, "raw": raw, "no_header": no_header })
                    } else {
                        json!({ "workspace": dest, "message": message, "from": from, "raw": raw, "no_header": no_header })
                    };
                    (call_session_rpc_sync(bind, "agent.broadcast", params)?, "json")
                }
                AgentAction::Open { harness, workspace, name, cwd, focus, wait_ready, reuse, template, timeout } => (
                    call_session_rpc_sync(bind, "agent.open", json!({
                        "harness": harness,
                        "workspace": workspace,
                        "name": name,
                        "cwd": cwd,
                        "focus": focus,
                        "wait_ready": wait_ready,
                        "reuse": reuse,
                        "template": template,
                        "timeout_ms": timeout
                    }))?,
                    "json",
                ),
            };
            print_agent_result(&resp, json_mode, kind)?;
            return Ok(true);
        }
        Commands::Version => {
            println!("lattice {} (protocol={})", env!("CARGO_PKG_VERSION"), PROTOCOL_VERSION);
            return Ok(true);
        }
        Commands::Bindings => {
            let resp = call_session_rpc_sync(bind, "bindings.info", json!({}))?;
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Notify { target, message, kind, headline, title, harness } => {
            let resp = call_session_rpc_sync(
                bind,
                "notifications.push",
                json!({
                    "target": resolve_target_arg(target.clone()),
                    "message": message,
                    "kind": kind,
                    "headline": headline,
                    "title": title,
                    "harness": harness,
                }),
            )?;
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Events => {
            run_events_stream(bind)?;
            return Ok(true);
        }
        Commands::Rpc { .. } => {
            run_rpc_stdio_bridge(bind)?;
            return Ok(true);
        }
        Commands::Mcp { read_only, only, exclude } => {
            run_rust_mcp_stdio(bind, *read_only, only.clone(), exclude.clone())?;
            return Ok(true);
        }
        Commands::Presence => {
            let resp = call_session_rpc_sync(bind, "presence.list", json!({}))?;
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Batch { ops_json } => {
            let raw = match ops_json {
                Some(s) => s.clone(),
                None => {
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf)?;
                    buf
                }
            };
            let ops: Value = serde_json::from_str(raw.trim())?;
            let resp = call_session_rpc_sync(bind, "session.batch", json!({ "ops": ops }))?;
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Dag { action } => {
            let brief = !json_mode;
            let (resp, mode) = match action {
                DagAction::New { name, nodes, nodes_pos, target } => {
                    let spec = nodes.clone().or_else(|| nodes_pos.clone()).unwrap_or_default();
                    (
                        call_session_rpc_sync(bind, "dag.create", json!({
                            "title": name,
                            "nodes": spec,
                            "target": target.clone().map(resolve_target_arg),
                            "brief": brief
                        }))?,
                        "summary",
                    )
                }
                DagAction::Load { template, target, title, merge } => (
                    call_session_rpc_sync(bind, "dag.load", json!({
                        "template": template,
                        "target": target.clone().map(resolve_target_arg),
                        "title": title,
                        "merge": merge,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Templates => (
                    call_session_rpc_sync(bind, "dag.templates", json!({}))?,
                    "templates",
                ),
                DagAction::SaveTemplate { name, target, title, description } => (
                    call_session_rpc_sync(bind, "dag.save_template", json!({
                        "name": name,
                        "target": target.clone().map(resolve_target_arg),
                        "title": title,
                        "description": description
                    }))?,
                    "json",
                ),
                DagAction::Clone { source, target, keep_state } => (
                    call_session_rpc_sync(bind, "dag.clone", json!({
                        "source": resolve_target_arg(source.clone()),
                        "target": target.clone().map(resolve_target_arg),
                        "reset": !keep_state,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Add { nodes, target } => (
                    call_session_rpc_sync(bind, "dag.add", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "nodes": nodes,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Rework { node, reason_pos, note, after, rerun, prompt, criteria, target } => (
                    call_session_rpc_sync(bind, "dag.rework", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "reason": note.clone().or_else(|| reason_pos.clone()),
                        "after": after,
                        "rerun": rerun,
                        "prompt": prompt,
                        "criteria": criteria,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Start { node, owner, note, target } => (
                    call_session_rpc_sync(bind, "dag.set", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "action": "start",
                        "owner": owner,
                        "note": note,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Done { node, result_pos, result, owner, target } => (
                    call_session_rpc_sync(bind, "dag.set", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "action": "done",
                        "result": result.clone().or_else(|| result_pos.clone()),
                        "owner": owner,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Fail { node, result_pos, result, target } => (
                    call_session_rpc_sync(bind, "dag.set", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "action": "fail",
                        "result": result.clone().or_else(|| result_pos.clone()),
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Skip { node, result, target } => (
                    call_session_rpc_sync(bind, "dag.set", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "action": "skip",
                        "result": result,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Note { node, result, target } => (
                    call_session_rpc_sync(bind, "dag.set", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "node": node,
                        "action": "note",
                        "result": result,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Batch { ops, target } => (
                    call_session_rpc_sync(bind, "dag.batch", json!({
                        "target": target.clone().map(resolve_target_arg),
                        "ops": ops,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Status { target, target_flag, full } => {
                    let t = target_flag.clone().or_else(|| target.clone()).map(resolve_target_arg);
                    let fmt = if !json_mode {
                        "text"
                    } else if *full {
                        "full"
                    } else {
                        "compact"
                    };
                    (call_session_rpc_sync(bind, "dag.status", json!({ "target": t, "format": fmt }))?, "status")
                }
                DagAction::List => (
                    call_session_rpc_sync(bind, "dag.list", json!({ "format": "summary" }))?,
                    "list",
                ),
                DagAction::Path { target, target_flag } => {
                    let t = target_flag.clone().or_else(|| target.clone()).map(resolve_target_arg);
                    (call_session_rpc_sync(bind, "dag.path", json!({ "target": t }))?, "path")
                }
                DagAction::Ready { target, target_flag } => {
                    let t = target_flag.clone().or_else(|| target.clone()).map(resolve_target_arg);
                    let fmt = if json_mode { "json" } else { "ids" };
                    (call_session_rpc_sync(bind, "dag.ready", json!({ "target": t, "format": fmt }))?, "ready")
                }
                DagAction::Reset { target, target_flag, empty } => {
                    let t = target_flag.clone().or_else(|| target.clone()).map(resolve_target_arg);
                    (
                        call_session_rpc_sync(bind, "dag.reset", json!({ "target": t, "empty": empty, "brief": brief }))?,
                        "summary",
                    )
                }
                DagAction::Rm { target, target_flag, all } => {
                    let t = target_flag.clone().or_else(|| target.clone()).map(resolve_target_arg);
                    (call_session_rpc_sync(bind, "dag.rm", json!({ "target": t, "all": all }))?, "json")
                }
            };
            if let Some(err) = resp.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("dag rpc error");
                if json_mode || mode == "json" {
                    println!("{}", serde_json::to_string(&resp)?);
                }
                return Err(msg.to_string().into());
            }
            let out = resp.get("result").unwrap_or(&resp);
            if json_mode || mode == "json" {
                println!("{}", serde_json::to_string(out)?);
            } else if mode == "status" {
                if let Some(txt) = out.get("text").and_then(|v| v.as_str()) {
                    println!("{txt}");
                } else {
                    println!("{}", serde_json::to_string(out)?);
                }
            } else if mode == "path" {
                println!("{}", out["file"].as_str().unwrap_or(""));
            } else if mode == "templates" {
                if let Some(arr) = out.get("templates").and_then(|v| v.as_array()) {
                    for tpl in arr {
                        let id = tpl["id"].as_str().unwrap_or("");
                        let title = tpl["title"].as_str().unwrap_or("");
                        let count = tpl["node_count"].as_u64().unwrap_or(0);
                        let desc = tpl["description"].as_str().unwrap_or("");
                        println!("{id:<16} ({count} nodes)  {title} — {desc}");
                    }
                }
            } else if mode == "list" {
                if let Some(arr) = out.get("dags").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        println!("No active pane DAGs.");
                    } else {
                        for d in arr {
                            let target = d["target"].as_str().unwrap_or("");
                            let agent = d["agent"].as_str().unwrap_or("-");
                            let title = d["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("(empty)");
                            let done = d["done_count"].as_u64().unwrap_or(0);
                            let total = d["total"].as_u64().unwrap_or(0);
                            let state = d["state"].as_str().unwrap_or("empty");
                            println!("{target:<12} {agent:<18} [{done}/{total} {state:<7}]  {title}");
                        }
                    }
                }
            } else if mode == "ready" {
                let ids: Vec<&str> = out["ready"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                println!("{}", ids.join(" "));
            } else {
                let target = out["target"].as_str().unwrap_or("");
                let agent = out["agent"].as_str().unwrap_or("");
                let title = out["title"].as_str().unwrap_or("");
                let done = out["done"].as_u64().unwrap_or(0);
                let total = out["total"].as_u64().unwrap_or(0);
                let pct = out["pct"].as_u64().unwrap_or(0);
                let state = out["state"].as_str().unwrap_or("");
                let ready: Vec<&str> = out["ready"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                let ready_part = if ready.is_empty() { String::new() } else { format!(" ready:{}", ready.join(",")) };
                let label = if agent.is_empty() { target.to_string() } else { format!("{agent}({target})") };
                println!("{label} \"{title}\" [{done}/{total} {pct}% {state}]{ready_part}");
            }
            return Ok(true);
        }
        Commands::Watch { action } => {
            let read_opt_file = |text: &Option<String>, file: &Option<PathBuf>| -> Result<Option<String>, Box<dyn std::error::Error>> {
                if let Some(f) = file {
                    return Ok(Some(std::fs::read_to_string(f)?));
                }
                Ok(text.clone())
            };
            let pick_id = |pos: &Option<String>, flag: &Option<String>| -> String {
                flag.clone().or_else(|| pos.clone()).unwrap_or_default()
            };
            let (resp, kind) = match action {
                WatchAction::Start {
                    target_pos,
                    target,
                    id,
                    message,
                    message_file,
                    steps,
                    step_loop,
                    goal,
                    goal_file,
                    interval,
                    on_idle,
                    ttl,
                    max_ticks,
                    max_misses,
                    no_initial_tick,
                    until_dag_done,
                    stop_on,
                    allow_shell,
                    force,
                } => {
                    let tgt = target
                        .clone()
                        .or_else(|| target_pos.clone())
                        .map(resolve_target_arg)
                        .unwrap_or_default();
                    let msg_val = read_opt_file(message, message_file)?;
                    let goal_val = read_opt_file(goal, goal_file)?;
                    (
                        call_session_rpc_sync(
                            bind,
                            "watch.start",
                            json!({
                                "target": tgt,
                                "id": id,
                                "message": msg_val,
                                "steps": steps,
                                "step_loop": step_loop,
                                "goal": goal_val,
                                "interval": interval,
                                "on_idle": on_idle,
                                "ttl": ttl,
                                "max_ticks": max_ticks,
                                "max_misses": max_misses,
                                "no_initial_tick": no_initial_tick,
                                "until_dag_done": until_dag_done,
                                "stop_on": stop_on,
                                "allow_shell": allow_shell,
                                "force": force
                            }),
                        )?,
                        "watch",
                    )
                }
                WatchAction::Set {
                    id_pos,
                    id,
                    message,
                    message_file,
                    goal,
                    clear_goal,
                    interval,
                    ttl,
                    clear_ttl,
                    max_ticks,
                    clear_max_ticks,
                    target,
                    on_idle,
                    until_dag_done,
                } => {
                    let msg_val = read_opt_file(message, message_file)?;
                    (
                        call_session_rpc_sync(
                            bind,
                            "watch.set",
                            json!({
                                "id": pick_id(id_pos, id),
                                "message": msg_val,
                                "goal": goal,
                                "clear_goal": clear_goal,
                                "interval": interval,
                                "ttl": ttl,
                                "clear_ttl": clear_ttl,
                                "max_ticks": max_ticks,
                                "clear_max_ticks": clear_max_ticks,
                                "target": target.clone().map(resolve_target_arg),
                                "on_idle": on_idle,
                                "until_dag_done": until_dag_done
                            }),
                        )?,
                        "watch",
                    )
                }
                WatchAction::Pause { id_pos, id, reason, all } => (
                    call_session_rpc_sync(bind, "watch.pause", json!({ "id": pick_id(id_pos, id), "reason": reason, "all": all }))?,
                    if *all { "json" } else { "watch" },
                ),
                WatchAction::Resume { id_pos, id, all } => (
                    call_session_rpc_sync(bind, "watch.resume", json!({ "id": pick_id(id_pos, id), "all": all }))?,
                    if *all { "json" } else { "watch" },
                ),
                WatchAction::On { id_pos, id, target, all } => (
                    call_session_rpc_sync(bind, "watch.on", json!({ "id": pick_id(id_pos, id), "target": target.clone().map(resolve_target_arg), "all": all }))?,
                    if *all { "json" } else { "watch" },
                ),
                WatchAction::Off { id_pos, id, reason, all } => (
                    call_session_rpc_sync(bind, "watch.off", json!({ "id": pick_id(id_pos, id), "reason": reason, "all": all }))?,
                    if *all { "json" } else { "watch" },
                ),
                WatchAction::Toggle { id_pos, id } => (
                    call_session_rpc_sync(bind, "watch.toggle", json!({ "id": pick_id(id_pos, id) }))?,
                    "watch",
                ),
                WatchAction::Global { state } => {
                    let enabled = state.as_deref().map(|s| matches!(s.to_lowercase().as_str(), "on" | "true" | "1" | "enable" | "enabled"));
                    (
                        call_session_rpc_sync(bind, "watch.global", json!({ "enabled": enabled }))?,
                        "global",
                    )
                }
                WatchAction::Stop { id_pos, id, reason, all } => (
                    call_session_rpc_sync(bind, "watch.stop", json!({ "id": pick_id(id_pos, id), "reason": reason, "all": all }))?,
                    if *all { "json" } else { "watch" },
                ),
                WatchAction::Once { id_pos, id, force } => (
                    call_session_rpc_sync(bind, "watch.once", json!({ "id": pick_id(id_pos, id), "force": force }))?,
                    "once",
                ),
                WatchAction::Status { id_pos, id } => {
                    let wid = pick_id(id_pos, id);
                    (
                        call_session_rpc_sync(bind, "watch.status", json!({ "id": if wid.is_empty() { Value::Null } else { Value::String(wid) } }))?,
                        "status",
                    )
                }
                WatchAction::Jobs => (call_session_rpc_sync(bind, "watch.jobs", json!({}))?, "jobs"),
                WatchAction::Logs { id_pos, id, lines } => (
                    call_session_rpc_sync(bind, "watch.logs", json!({ "id": pick_id(id_pos, id), "lines": lines }))?,
                    "logs",
                ),
                WatchAction::History { id, limit } => (
                    call_session_rpc_sync(bind, "watch.history", json!({ "id": id, "limit": limit }))?,
                    "history",
                ),
                WatchAction::Restart {
                    reference,
                    target,
                    id,
                    interval,
                    ttl,
                    clear_ttl,
                    max_ticks,
                    clear_max_ticks,
                    force,
                    dry_run,
                } => (
                    call_session_rpc_sync(
                        bind,
                        "watch.restart",
                        json!({
                            "ref": reference,
                            "target": target.clone().map(resolve_target_arg),
                            "id": id,
                            "interval": interval,
                            "ttl": ttl,
                            "clear_ttl": clear_ttl,
                            "max_ticks": max_ticks,
                            "clear_max_ticks": clear_max_ticks,
                            "force": force,
                            "dry_run": dry_run
                        }),
                    )?,
                    if *dry_run { "json" } else { "watch" },
                ),
                WatchAction::Panes { search } => (
                    call_session_rpc_sync(bind, "watch.panes", json!({ "search": search }))?,
                    "panes",
                ),
                WatchAction::Kill { arg1, arg2, in_dur, at_ts, schedule, reason, dry_run } => {
                    if arg1 == "list" || arg1 == "ls" {
                        (call_session_rpc_sync(bind, "watch.kill.list", json!({}))?, "kills")
                    } else if arg1 == "cancel" || arg1 == "rm" {
                        let sid = arg2.clone().unwrap_or_default();
                        (call_session_rpc_sync(bind, "watch.kill.cancel", json!({ "schedule_id": sid }))?, "json")
                    } else {
                        let inferred_in = in_dur.clone().or_else(|| {
                            arg2.as_ref().filter(|s| !s.contains('T') && !s.contains('-')).cloned()
                        });
                        let inferred_at = at_ts.clone().or_else(|| {
                            arg2.as_ref().filter(|s| s.contains('T') || s.contains('-')).cloned()
                        });
                        (
                            call_session_rpc_sync(
                                bind,
                                "watch.kill.schedule",
                                json!({
                                    "watch_id": arg1,
                                    "in": inferred_in,
                                    "at": inferred_at,
                                    "schedule_id": schedule,
                                    "reason": reason,
                                    "dry_run": dry_run
                                }),
                            )?,
                            "json",
                        )
                    }
                }
                WatchAction::Rm { id } => (call_session_rpc_sync(bind, "watch.remove", json!({ "id": id }))?, "json"),
            };
            if let Some(err) = resp.get("error") {
                let msg = err.get("message").and_then(|v| v.as_str()).unwrap_or("watch rpc error");
                if json_mode {
                    println!("{}", serde_json::to_string(&resp)?);
                }
                return Err(msg.to_string().into());
            }
            let out = resp.get("result").unwrap_or(&resp);
            if json_mode || kind == "json" {
                println!("{}", serde_json::to_string(out)?);
            } else if kind == "global" {
                let on = out["global_enabled"].as_bool().unwrap_or(true);
                println!("Watches global loops: {}", if on { "ON" } else { "OFF" });
            } else if kind == "watch" {
                let w = out.get("watch").unwrap_or(out);
                let id = w["id"].as_str().unwrap_or("");
                let st = w["status"].as_str().unwrap_or("");
                let tgt = w["target"].as_str().unwrap_or("");
                let lbl = w["target_label"].as_str().unwrap_or("");
                let iv = w["interval_secs"].as_u64().unwrap_or(0);
                let ticks = w["tick_count"].as_u64().unwrap_or(0);
                let mode = w["mode"].as_str().unwrap_or("interval");
                let dag_flag = if w["until_dag_done"].as_bool().unwrap_or(false) { " until-dag-done" } else { "" };
                println!("{id} [{st}] -> {lbl}({tgt}) every {iv}s ({mode}{dag_flag}) ticks={ticks}");
            } else if kind == "once" {
                let outcome = out["outcome"].as_str().unwrap_or("");
                let w = out.get("watch").unwrap_or(out);
                println!("{} -> {} (ticks={})", w["id"].as_str().unwrap_or(""), outcome, w["tick_count"].as_u64().unwrap_or(0));
            } else if kind == "status" || kind == "jobs" {
                let glob = out["global_enabled"].as_bool().unwrap_or(true);
                if !glob {
                    println!("(GLOBAL LOOPS: OFF — run `lattice watch global on` to resume)");
                }
                if let Some(w) = out.get("watch").filter(|v| v.is_object()) {
                    println!(
                        "{} [{}] target={}({}) agent={} ticks={} interval={}s mode={}",
                        w["id"].as_str().unwrap_or(""),
                        w["status"].as_str().unwrap_or(""),
                        w["target_label"].as_str().unwrap_or(""),
                        w["live_target"].as_str().or_else(|| w["target"].as_str()).unwrap_or(""),
                        w["live_agent_state"].as_str().unwrap_or("?"),
                        w["tick_count"].as_u64().unwrap_or(0),
                        w["interval_secs"].as_u64().unwrap_or(0),
                        w["mode"].as_str().unwrap_or("interval")
                    );
                    if let Some(g) = w["goal"].as_str() {
                        println!("  goal: {g}");
                    }
                    println!("  message: {}", w["message"].as_str().unwrap_or(""));
                    if let Some(r) = w["stopped_reason"].as_str().filter(|s| !s.is_empty()) {
                        println!("  reason: {r}");
                    }
                } else if let Some(arr) = out.get("watches").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        println!("No watches configured.");
                    } else {
                        for w in arr {
                            let due = w["due_in_secs"].as_u64().map(|s| format!("in {s}s")).unwrap_or_else(|| "-".into());
                            println!(
                                "{:<18} {:<8} {:<16} {:<10} ticks={:<4} every {:<4}s due={:<7} {}",
                                w["id"].as_str().unwrap_or(""),
                                w["status"].as_str().unwrap_or(""),
                                w["target_label"].as_str().unwrap_or(""),
                                w["live_agent_state"].as_str().unwrap_or("?"),
                                w["tick_count"].as_u64().unwrap_or(0),
                                w["interval_secs"].as_u64().unwrap_or(0),
                                due,
                                w["goal"].as_str().or_else(|| w["message"].as_str()).unwrap_or("").chars().take(50).collect::<String>()
                            );
                        }
                    }
                }
                if let Some(ks) = out.get("kills").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
                    println!("Scheduled kills:");
                    for k in ks {
                        println!(
                            "  {:<18} {:<10} watch={:<16} at={}",
                            k["id"].as_str().unwrap_or(""),
                            k["status"].as_str().unwrap_or(""),
                            k["watch_id"].as_str().unwrap_or(""),
                            k["fire_at_iso"].as_str().unwrap_or("")
                        );
                    }
                }
            } else if kind == "logs" {
                if let Some(arr) = out.get("events").and_then(|v| v.as_array()) {
                    for ev in arr {
                        println!(
                            "{} {:<14} actor={:<10} {}",
                            ev["ts"].as_str().unwrap_or(""),
                            ev["event"].as_str().unwrap_or(""),
                            ev["actor"].as_str().unwrap_or(""),
                            ev.get("reason")
                                .or_else(|| ev.get("agent_status"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                        );
                    }
                }
            } else if kind == "history" {
                if let Some(arr) = out.get("runs").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        println!("No watch history.");
                    } else {
                        for r in arr {
                            println!(
                                "{:<28} target={:<12} every {:<4}s source={:<12} {}",
                                r["run_id"].as_str().unwrap_or(""),
                                r["target"].as_str().unwrap_or(""),
                                r["interval_secs"].as_u64().unwrap_or(0),
                                r["source"].as_str().unwrap_or(""),
                                r["goal"].as_str().or_else(|| r["message"].as_str()).unwrap_or("").chars().take(48).collect::<String>()
                            );
                        }
                    }
                }
            } else if kind == "kills" {
                if let Some(arr) = out.get("kills").and_then(|v| v.as_array()) {
                    if arr.is_empty() {
                        println!("No scheduled kills.");
                    } else {
                        for k in arr {
                            println!(
                                "{:<18} {:<10} watch={:<16} at={}",
                                k["id"].as_str().unwrap_or(""),
                                k["status"].as_str().unwrap_or(""),
                                k["watch_id"].as_str().unwrap_or(""),
                                k["fire_at_iso"].as_str().unwrap_or("")
                            );
                        }
                    }
                }
            } else if kind == "panes" {
                if let Some(matches) = out.get("matches").and_then(|v| v.as_array()) {
                    for p in matches {
                        let ag = if p["is_agent"].as_bool().unwrap_or(false) {
                            format!("{} · {}", p["harness"].as_str().unwrap_or(""), p["state"].as_str().unwrap_or("idle"))
                        } else {
                            "no agent".to_string()
                        };
                        println!(
                            "{:<10} [{}] {:<16} cwd={} — {}",
                            p["target"].as_str().unwrap_or(""),
                            ag,
                            p["display_name"].as_str().unwrap_or(""),
                            p["cwd"].as_str().unwrap_or(""),
                            p["hint"].as_str().unwrap_or("")
                        );
                    }
                } else if let Some(wss) = out.get("workspaces").and_then(|v| v.as_array()) {
                    for ws in wss {
                        println!("{} \"{}\"", ws["id"].as_str().unwrap_or(""), ws["name"].as_str().unwrap_or(""));
                        if let Some(tabs) = ws.get("tabs").and_then(|v| v.as_array()) {
                            for t in tabs {
                                println!("  {} \"{}\"", t["id"].as_str().unwrap_or(""), t["name"].as_str().unwrap_or(""));
                                if let Some(ps) = t.get("panes").and_then(|v| v.as_array()) {
                                    for p in ps {
                                        let ag = if p["is_agent"].as_bool().unwrap_or(false) {
                                            format!("{} · {}", p["harness"].as_str().unwrap_or(""), p["state"].as_str().unwrap_or("idle"))
                                        } else {
                                            "no agent".to_string()
                                        };
                                        println!(
                                            "    {} [{}] \"{}\" — {}",
                                            p["target"].as_str().unwrap_or(""),
                                            ag,
                                            p["display_name"].as_str().unwrap_or(""),
                                            p["hint"].as_str().unwrap_or("")
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            return Ok(true);
        }
        Commands::Machines { action } => {
            let resp = match action {
                MachinesAction::List => call_session_rpc_sync(bind, "machines.list", json!({}))?,
                MachinesAction::Add {
                    label,
                    ssh,
                    tailcat,
                    remote_port,
                } => {
                    let params = if let Some(tc_addr) = tailcat {
                        json!({
                            "label": label,
                            "mode": "tailcat",
                            "tailcat": tc_addr,
                            "remote_port": remote_port
                        })
                    } else if let Some(ssh_host) = ssh {
                        json!({
                            "label": label,
                            "mode": "ssh",
                            "ssh": ssh_host,
                            "remote_port": remote_port
                        })
                    } else {
                        return Err("specify either --ssh <user@host> or --tailcat <tc-addr>".into());
                    };
                    call_session_rpc_sync(bind, "machines.add", params)?
                }
                MachinesAction::Status { id } => call_session_rpc_sync(bind, "machines.status", json!({ "id": id }))?,
                MachinesAction::Reconnect { id } => call_session_rpc_sync(bind, "machines.reconnect", json!({ "id": id }))?,
                MachinesAction::Rename { id, label } => call_session_rpc_sync(bind, "machines.rename", json!({ "id": id, "label": label }))?,
                MachinesAction::Remove { id } => call_session_rpc_sync(bind, "machines.remove", json!({ "id": id }))?,
                MachinesAction::Mesh => call_session_rpc_sync(bind, "mesh.peers", json!({}))?,
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Tailcat { action } => {
            match action {
                TailcatAction::Status => {
                    let resp = call_session_rpc_sync(bind, "machines.tailcat.status", json!({}))?;
                    print_session_rpc_result(&resp)?;
                }
                TailcatAction::Serve {
                    regenerate,
                    port,
                    standalone,
                    key,
                    no_host: _,
                } => {
                    // The host (daemon + host API) was already ensured in main().
                    let port = port.clone().unwrap_or_else(|| bind.web_port.to_string());
                    let is_root = lattice_daemon::current_process_is_root();
                    for raw_p in port.split(',') {
                        let parsed: u16 = raw_p
                            .trim()
                            .parse()
                            .map_err(|_| format!("invalid --port '{raw_p}'"))?;
                        lattice_daemon::validate_unprivileged_port(parsed, is_root)?;
                    }
                    if *standalone {
                        let key_path = lattice_tailcat::key_file_path(key);
                        lattice_tailcat::serve(&key_path, *regenerate, &port)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    } else {
                        let target_port: u16 = port
                            .split(',')
                            .next()
                            .and_then(|p| p.trim().parse().ok())
                            .unwrap_or(bind.web_port);
                        let resp = call_session_rpc_sync(
                            bind,
                            "machines.tailcat.start",
                            json!({ "regenerate": regenerate, "target_port": target_port }),
                        )?;
                        print_session_rpc_result(&resp)?;
                        if let Some(addr) = resp
                            .get("result")
                            .and_then(|r| r.get("address"))
                            .and_then(Value::as_str)
                            .filter(|a| !a.is_empty())
                        {
                            eprintln!(
                                "\nThis computer is reachable over Tailcat. Paste this address into the Lattice Web UI on any computer:\n\n  {addr}\n\nThe host keeps running in the background; stop it with `lattice tailcat stop` and `lattice host stop`."
                            );
                        }
                    }
                }
                TailcatAction::Stop { remove_identity } => {
                    let resp = call_session_rpc_sync(
                        bind,
                        "machines.tailcat.stop",
                        json!({ "remove_identity": remove_identity }),
                    )?;
                    print_session_rpc_result(&resp)?;
                }
                TailcatAction::Join {
                    label,
                    address,
                    remote_port,
                } => {
                    let resp = call_session_rpc_sync(
                        bind,
                        "machines.add",
                        json!({
                            "label": label,
                            "mode": "tailcat",
                            "tailcat": address,
                            "remote_port": remote_port
                        }),
                    )?;
                    print_session_rpc_result(&resp)?;
                }
                TailcatAction::Forward {
                    bind: bind_addr,
                    address,
                    mappings,
                } => {
                    let specs_csv = mappings.join(",");
                    lattice_tailcat::forward(address, bind_addr, &specs_csv)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                }
                TailcatAction::Ping {
                    address,
                    until_direct,
                    timeout_ms,
                } => {
                    let res = lattice_tailcat::ping(address, *until_direct, *timeout_ms)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TailcatAction::Parse { address } => {
                    let res = lattice_tailcat::parse_address(address)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TailcatAction::Genkey { key, force, delete } => {
                    let key_path = lattice_tailcat::key_file_path(key);
                    if *delete {
                        if key_path.exists() {
                            std::fs::remove_file(&key_path)?;
                        }
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "deleted": true,
                                "key_path": key_path,
                                "engine": lattice_tailcat::version()
                            }))?
                        );
                    } else {
                        let res = lattice_tailcat::genkey(&key_path, *force)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    }
                }
            }
            return Ok(true);
        }
        Commands::Devices { action } => {
            let resp = match action {
                DevicesAction::List => call_session_rpc_sync(bind, "devices.list", json!({}))?,
                DevicesAction::Pair => call_session_rpc_sync(bind, "devices.pair", json!({}))?,
                DevicesAction::Cancel { id } => call_session_rpc_sync(bind, "devices.cancel", json!({ "id": id }))?,
                DevicesAction::Rename { id, label } => call_session_rpc_sync(bind, "devices.rename", json!({ "id": id, "label": label }))?,
                DevicesAction::Revoke { id } => call_session_rpc_sync(bind, "devices.revoke", json!({ "id": id }))?,
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Session { action } => {
            let resp = match action {
                SessionAction::State { fresh } => {
                    call_session_rpc_sync(bind, "session.state", json!({ "fresh": fresh }))?
                }
                SessionAction::Apply { file } => {
                    let raw = if file == "-" {
                        let mut buf = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                        buf
                    } else {
                        std::fs::read_to_string(file)?
                    };
                    let spec: serde_json::Value = serde_json::from_str(&raw)?;
                    call_session_rpc_sync(bind, "session.apply", json!({ "spec": spec }))?
                }
                SessionAction::Sidebar { width } => {
                    call_session_rpc_sync(bind, "session.ui.set", json!({ "sidebar_width": width }))?
                }
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Workspace { action } => {
            let resp = match action {
                WorkspaceAction::List => call_session_rpc_sync(bind, "session.workspace.list", json!({}))?,
                WorkspaceAction::Get { workspace } => call_session_rpc_sync(bind, "session.workspace.get", json!({ "workspace_id": workspace }))?,
                WorkspaceAction::Open { name, cwd, program, label, focus, wait_ready, timeout, session } => call_session_rpc_sync(
                    bind,
                    "session.workspace.open",
                    json!({ "name": name, "cwd": cwd, "program": program, "label": label, "focus": focus, "wait_ready": wait_ready, "timeout_ms": timeout, "session_id": session }),
                )?,
                WorkspaceAction::Rename { workspace, name } => call_session_rpc_sync(bind, "session.workspace.rename", json!({ "workspace_id": workspace, "name": name }))?,
                WorkspaceAction::Move { workspace, direction } => call_session_rpc_sync(bind, "session.workspace.move", json!({ "workspace_id": workspace, "direction": direction }))?,
                WorkspaceAction::Close { workspace, force } => call_session_rpc_sync(
                    bind,
                    "session.workspace.close",
                    json!({ "workspace_id": workspace, "force": force }),
                )?,
                WorkspaceAction::Focus { workspace, session, all_viewers } => call_session_rpc_sync(bind, "session.workspace.focus", json!({ "workspace_id": workspace, "session_id": session, "all_viewers": all_viewers }))?,
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Tab { action } => {
            let resp = match action {
                TabAction::List { workspace } => call_session_rpc_sync(bind, "session.tab.list", json!({ "workspace_id": workspace }))?,
                TabAction::Get { target } => call_session_rpc_sync(bind, "session.tab.get", json!({ "target": target }))?,
                TabAction::Open { workspace, workspace_flag, name, program, cwd, focus, session } => call_session_rpc_sync(
                    bind,
                    "session.tab.open",
                    json!({ "workspace_id": workspace_flag.as_ref().or(workspace.as_ref()), "name": name, "program": program, "cwd": cwd, "focus": focus, "session_id": session }),
                )?,
                TabAction::Rename { workspace_or_target, tab_or_name, name } => {
                    let params = match name {
                        Some(n) => json!({ "workspace_id": workspace_or_target, "tab_id": tab_or_name, "name": n }),
                        None => json!({ "workspace_id": "", "tab_id": workspace_or_target, "name": tab_or_name }),
                    };
                    call_session_rpc_sync(bind, "session.tab.rename", params)?
                }
                TabAction::Move { workspace, tab, direction, to_workspace } => call_session_rpc_sync(
                    bind,
                    "session.tab.move",
                    json!({ "workspace_id": workspace, "tab_id": tab, "direction": direction, "target_workspace_id": to_workspace }),
                )?,
                TabAction::Layout { target, layout, split_id, ratio, ratios, col, col_bottom, row } => call_session_rpc_sync(
                    bind,
                    "session.tab.layout",
                    json!({
                        "target": target,
                        "layout": layout,
                        "split_id": split_id,
                        "ratio": ratio,
                        "ratios": ratios,
                        "col": col,
                        "col_bottom": col_bottom,
                        "row": row
                    }),
                )?,
                TabAction::Close { workspace_or_target, tab, force } => {
                    let params = match tab {
                        Some(t) => json!({ "workspace_id": workspace_or_target, "tab_id": t, "force": force }),
                        None => json!({ "workspace_id": "", "tab_id": workspace_or_target, "force": force }),
                    };
                    call_session_rpc_sync(bind, "session.tab.close", params)?
                }
                TabAction::Focus { target, session, all_viewers } => call_session_rpc_sync(bind, "session.tab.focus", json!({ "target": target, "session_id": session, "all_viewers": all_viewers }))?,
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        Commands::Pane { action } => {
            let resp = match action {
                PaneAction::List => call_session_rpc_sync(bind, "session.pane.list", json!({}))?,
                PaneAction::Get { target } => call_session_rpc_sync(bind, "session.pane.get", json!({ "target": resolve_target_arg(target.clone()) }))?,
                PaneAction::Find { harness, state, workspace, cwd, name, query } => call_session_rpc_sync(
                    bind,
                    "session.pane.find",
                    json!({ "harness": harness, "state": state, "workspace": workspace, "cwd": cwd, "name": name, "query": query }),
                )?,
                PaneAction::Open { target, workspace, tab, direction, ratio, program, cwd, focus, session } => call_session_rpc_sync(
                    bind,
                    "session.pane.open",
                    json!({ "target": target.clone().map(resolve_target_arg), "workspace_id": workspace, "tab_id": tab, "direction": direction, "ratio": ratio, "program": program, "cwd": cwd, "focus": focus, "session_id": session }),
                )?,
                PaneAction::Split { target, direction, ratio, program, cwd, focus, session } => call_session_rpc_sync(
                    bind,
                    "session.pane.split",
                    json!({ "target": resolve_target_arg(target.clone()), "direction": direction, "ratio": ratio, "program": program, "cwd": cwd, "focus": focus, "session_id": session }),
                )?,
                PaneAction::Read { target, lines } => call_session_rpc_sync(bind, "session.pane.read", json!({ "target": resolve_target_arg(target.clone()), "lines": lines }))?,
                PaneAction::Tell { target, message, attach, from, raw, no_enter, expect, if_state } => {
                    let t = resolve_target_arg(target.clone());
                    if !attach.is_empty() {
                        call_session_rpc_sync(bind, "session.pane.attach", json!({ "target": t, "file_paths": attach, "message": message, "mode": "chat", "submit": !no_enter }))?
                    } else {
                        call_session_rpc_sync(bind, "session.pane.tell", json!({ "target": t, "message": message, "from": from, "raw": raw, "submit": !no_enter, "expect": expect, "if_state": if_state }))?
                    }
                }
                PaneAction::Ask { target, message, attach, r#match, regex, until, timeout } => {
                    let t = resolve_target_arg(target.clone());
                    if !attach.is_empty() {
                        let _ = call_session_rpc_sync(bind, "session.pane.attach", json!({ "target": t, "file_paths": attach, "message": message, "mode": "chat", "submit": true }))?;
                        call_session_rpc_sync(bind, "session.pane.wait", json!({ "target": t, "match": r#match, "regex": regex, "until": until, "idle": r#match.is_none() && regex.is_none() && until.is_none(), "timeout_ms": timeout }))?
                    } else {
                        call_session_rpc_sync(bind, "session.pane.ask", json!({ "target": t, "message": message, "match": r#match, "regex": regex, "until": until, "timeout_ms": timeout }))?
                    }
                }
                PaneAction::Wait { target, r#match, regex, until, idle, timeout } => call_session_rpc_sync(
                    bind,
                    "session.pane.wait",
                    json!({ "target": resolve_target_arg(target.clone()), "match": r#match, "regex": regex, "until": until, "idle": idle, "timeout_ms": timeout }),
                )?,
                PaneAction::Broadcast { dest, message, from, raw, no_enter } => {
                    let is_list = dest.contains(',') || dest.contains(':');
                    let params = if is_list {
                        let targets: Vec<String> = dest.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                        json!({ "targets": targets, "message": message, "from": from, "raw": raw, "submit": !no_enter })
                    } else {
                        json!({ "workspace": dest, "message": message, "from": from, "raw": raw, "submit": !no_enter })
                    };
                    call_session_rpc_sync(bind, "session.pane.broadcast", params)?
                }
                PaneAction::Inbox { target, clear } => call_session_rpc_sync(bind, "session.pane.inbox", json!({ "target": target.clone().map(resolve_target_arg), "clear": clear }))?,
                PaneAction::Attach { target, files, message, mode, submit } => {
                    let has_msg = message.as_ref().is_some_and(|m| !m.trim().is_empty());
                    let t = resolve_target_arg(target.clone());
                    let effective_mode = mode
                        .as_deref()
                        .unwrap_or(if has_msg { "chat" } else { "terminal" });
                    attach_files_chunked_or_bus(
                        bind,
                        &t,
                        files,
                        message.as_deref(),
                        effective_mode,
                        *submit || has_msg,
                    )?
                }
                PaneAction::Scroll { target, direction, steps } => call_session_rpc_sync(bind, "session.pane.scroll", json!({ "target": resolve_target_arg(target.clone()), "direction": direction, "steps": steps }))?,
                PaneAction::SendText { target, text, bracketed, enter } => call_session_rpc_sync(bind, "session.pane.send_text", json!({ "target": resolve_target_arg(target.clone()), "text": text, "bracketed": bracketed, "enter": enter }))?,
                PaneAction::SendKeys { target, keys } => call_session_rpc_sync(bind, "session.pane.send_keys", json!({ "target": resolve_target_arg(target.clone()), "keys": keys }))?,
                PaneAction::Run { target, command } => call_session_rpc_sync(bind, "session.pane.run", json!({ "target": resolve_target_arg(target.clone()), "command": command }))?,
                PaneAction::Resize { target, direction, amount, split_id, ratio, width, height, delta, axis, cols, rows, lens } => call_session_rpc_sync(
                    bind,
                    "session.pane.resize",
                    json!({
                        "target": resolve_target_arg(target.clone()),
                        "direction": direction,
                        "amount": amount,
                        "split_id": split_id,
                        "ratio": ratio,
                        "width": width,
                        "height": height,
                        "delta": delta,
                        "axis": axis,
                        "cols": cols,
                        "rows": rows,
                        "lens": lens
                    }),
                )?,
                PaneAction::Rename { target, name, clear } => call_session_rpc_sync(
                    bind,
                    "session.pane.rename",
                    json!({
                        "target": resolve_target_arg(target.clone()),
                        "name": name.clone().unwrap_or_default(),
                        "clear": *clear || name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true)
                    }),
                )?,
                PaneAction::Move { target, direction, to_workspace, index } => call_session_rpc_sync(bind, "session.pane.move", json!({ "target": resolve_target_arg(target.clone()), "direction": direction, "target_workspace_id": to_workspace, "index": index }))?,
                PaneAction::Swap { target_a, target_b, direction } => call_session_rpc_sync(
                    bind,
                    "session.pane.swap",
                    json!({
                        "target": resolve_target_arg(target_a.clone()),
                        "other": target_b.clone().map(resolve_target_arg),
                        "direction": direction
                    }),
                )?,
                PaneAction::Focus { target, session, all_viewers } => call_session_rpc_sync(bind, "session.pane.focus", json!({ "target": resolve_target_arg(target.clone()), "session_id": session, "all_viewers": all_viewers }))?,
                PaneAction::Zoom { target, mode } => call_session_rpc_sync(bind, "session.pane.zoom", json!({ "target": resolve_target_arg(target.clone()), "mode": mode }))?,
                PaneAction::Clear { target } => call_session_rpc_sync(bind, "session.pane.clear", json!({ "target": resolve_target_arg(target.clone()) }))?,
                PaneAction::Interrupt { target } => call_session_rpc_sync(bind, "session.pane.interrupt", json!({ "target": resolve_target_arg(target.clone()) }))?,
                PaneAction::Kill { target, signal } => call_session_rpc_sync(bind, "session.pane.kill", json!({ "target": resolve_target_arg(target.clone()), "signal": signal }))?,
                PaneAction::Restart { target, program, cwd } => call_session_rpc_sync(bind, "session.pane.restart", json!({ "target": resolve_target_arg(target.clone()), "program": program, "cwd": cwd }))?,
                PaneAction::Close { target, force } => call_session_rpc_sync(
                    bind,
                    "session.pane.close",
                    json!({ "target": resolve_target_arg(target.clone()), "force": force }),
                )?,
                PaneAction::Status { target } => {
                    let params = match target {
                        Some(t) => json!({ "target": resolve_target_arg(t.clone()) }),
                        None => json!({}),
                    };
                    call_session_rpc_sync(bind, "session.pane.status", params)?
                }
            };
            print_session_rpc_result(&resp)?;
            return Ok(true);
        }
        _ => return Ok(false),
    }
}

/// `lattice` is also the daemon: `lattice daemon <args>` runs it.
fn bundled_daemon_args() -> Option<Vec<std::ffi::OsString>> {
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == "daemon") {
        args.remove(1);
        args[0] = "lattice daemon".into();
        return Some(args);
    }
    None
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(args) = bundled_daemon_args() {
        return lattice_daemon::cli::run_cli(args);
    }
    let cli = Cli::parse();
    // `lattice --runtime-dir X daemon start`: global flags came first, so clap
    // parsed them; hand them to the bundled daemon.
    if let Some(Commands::Daemon { args }) = &cli.command {
        let mut argv: Vec<std::ffi::OsString> = vec!["lattice daemon".into()];
        argv.extend(args.iter().map(Into::into));
        let sub = args.first().map(String::as_str);
        if matches!(sub, Some("start" | "stop" | "status")) {
            if let Some(rd) = &cli.runtime_dir {
                argv.extend(["--runtime-dir".into(), rd.into()]);
            }
        }
        if sub == Some("start") {
            if let Some(dd) = &cli.data_dir {
                argv.extend(["--data-dir".into(), dd.into()]);
            }
            if let Some(h) = &cli.orchestrator_harness {
                argv.extend(["--orchestrator-harness".into(), h.into()]);
            }
            if cli.tui_only && !args.iter().any(|a| a == "--tui-only" || a == "--local-only") {
                argv.push("--tui-only".into());
            }
        }
        return lattice_daemon::cli::run_cli(argv);
    }
    if cli.skill {
        print!("{LATTICE_CLI_SKILL}");
        return Ok(());
    }
    let bind = resolve_bind_context(&cli)?;
    if run_host_commands(&cli, &bind)? {
        return Ok(());
    }
    if let Some(ref cmd) = cli.command
        && try_run_fast_bus_command(&bind, cmd, cli.json)?
    {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_main(cli, bind.runtime_dir))
}

fn host_options(cli: &Cli, bind: &BindContext, bind_addr: &str, port: u16) -> host::HostOptions {
    host::HostOptions {
        runtime_dir: bind.runtime_dir.clone(),
        data_dir: cli.data_dir.clone(),
        orchestrator_harness: cli.orchestrator_harness.clone(),
        bind: bind_addr.to_string(),
        port,
    }
}

fn print_host_summary(status: &Value, json_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(status)?);
        return Ok(());
    }
    let listen = status["listen"].as_str().unwrap_or("?");
    let how = if status["started"].as_bool() == Some(true) {
        "started"
    } else {
        "already running"
    };
    eprintln!("Lattice host {how} on http://{listen} (daemon + host API)");
    Ok(())
}

/// `lattice host ...` and the host half of `lattice tailcat serve` (ADR-0022).
/// Returns true when the command was fully handled here.
fn run_host_commands(cli: &Cli, bind: &BindContext) -> Result<bool, Box<dyn std::error::Error>> {
    match &cli.command {
        Some(Commands::Host { action }) => {
            let default_action = HostAction::Start {
                port: None,
                bind: String::new(),
            };
            let action = action.as_ref().unwrap_or(&default_action);
            match action {
                HostAction::Start { port, bind: addr } => {
                    let addr = if addr.is_empty() { "127.0.0.1" } else { addr.as_str() };
                    let status = host::ensure_host(&host_options(cli, bind, addr, port.unwrap_or(cli.web_port)))?;
                    print_host_summary(&status, cli.json)?;
                }
                HostAction::Stop => {
                    let out = host::stop_host(&host_options(cli, bind, "127.0.0.1", cli.web_port))?;
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                HostAction::Status { port, bind: addr } => {
                    let out = host::host_status(&host_options(cli, bind, addr, port.unwrap_or(cli.web_port)))?;
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
            }
            Ok(true)
        }
        Some(Commands::Tailcat {
            action: TailcatAction::Serve { port, no_host, .. },
        }) if !*no_host && !host::is_host_child() && bind.machine.is_none() => {
            let first: u16 = match port {
                None => cli.web_port,
                Some(p) => p
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid --port '{p}'"))?,
            };
            lattice_daemon::validate_unprivileged_port(
                first,
                lattice_daemon::current_process_is_root(),
            )?;
            let status = host::ensure_host(&host_options(cli, bind, "127.0.0.1", first))?;
            print_host_summary(&status, false)?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

async fn async_main(cli: Cli, runtime_dir: PathBuf) -> Result<(), Box<dyn std::error::Error>> {

    let command = match cli.command {
        None | Some(Commands::Attach) => {
            return tui::run_tui(tui::TuiLaunchOptions {
                runtime_dir: tui::default_tui_runtime(Some(runtime_dir)),
                data_dir: cli.data_dir,
                orchestrator_harness: cli.orchestrator_harness,
                auto_start: !cli.no_auto_start,
                tui_only: cli.tui_only,
            })
            .await;
        }
        Some(c) => c,
    };

    match command {
        Commands::Attach
        | Commands::Version
        | Commands::Agents { .. }
        | Commands::Whoami
        | Commands::Find { .. }
        | Commands::Tell { .. }
        | Commands::Reply { .. }
        | Commands::Inbox { .. }
        | Commands::Read { .. }
        | Commands::Spawn { .. }
        | Commands::Agent { .. }
        | Commands::Workspace { .. }
        | Commands::Tab { .. }
        | Commands::Pane { .. }
        | Commands::Machines { .. }
        | Commands::Upload { .. }
        | Commands::Download { .. }
        | Commands::Tailcat { .. }
        | Commands::Presence
        | Commands::Devices { .. }
        | Commands::Batch { .. }
        | Commands::Dag { .. }
        | Commands::Watch { .. }
        | Commands::Notify { .. }
        | Commands::Bindings
        | Commands::Events
        | Commands::Rpc { .. }
        | Commands::Host { .. }
        | Commands::Mcp { .. } => unreachable!(),
        // Dispatched to the bundled daemon in main() before clap parsing.
        Commands::Daemon { .. } => unreachable!(),
        Commands::Orchestrator { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                OrchestratorAction::Status => client.call("orchestrator.status", json!({})).await?,
                OrchestratorAction::Chat { message } => {
                    client
                        .call("orchestrator.chat", json!({ "message": message }))
                        .await?
                }
                OrchestratorAction::Switch {
                    harness,
                    no_bootstrap,
                } => {
                    client
                        .call(
                            "orchestrator.switch_harness",
                            json!({ "harness": harness, "bootstrap": !no_bootstrap }),
                        )
                        .await?
                }
                OrchestratorAction::Bootstrap => {
                    client.call("orchestrator.bootstrap", json!({})).await?
                }
                OrchestratorAction::Restart { cols, rows } => {
                    client
                        .call(
                            "orchestrator.restart_pty",
                            json!({ "cols": cols, "rows": rows }),
                        )
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Bundle {
            action: BundleAction::Validate { file },
        } => {
            let src = fs::read_to_string(&file)?;
            let reg = SchemaRegistry::new();
            let doc = reg.validate_bundle_yaml(&src)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "valid": true,
                        "bundle_id": doc["metadata"]["id"],
                        "version": doc["metadata"]["version"],
                    }))?
                );
            } else {
                println!(
                    "VALID: {}@{} ({})",
                    doc["metadata"]["id"].as_str().unwrap_or(""),
                    doc["metadata"]["version"].as_str().unwrap_or(""),
                    file.display()
                );
            }
        }
        Commands::InitExamples => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client.call("registry.register_examples", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Ask { target_or_request: request, .. } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client
                .call("orchestrator.suggest", json!({ "request": request }))
                .await?;
            if !cli.json
                && let Some(arr) = resp["result"]["suggestions"].as_array()
            {
                println!("Orchestrator Agent Bundle suggestions:");
                for s in arr {
                    println!(
                        "  [score={}] {}@{} — {} ({})",
                        s["score"].as_u64().unwrap_or(0),
                        s["bundle_id"].as_str().unwrap_or(""),
                        s["version"].as_str().unwrap_or(""),
                        s["name"].as_str().unwrap_or(""),
                        s["reason"].as_str().unwrap_or(""),
                    );
                }
                return Ok(());
            }
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Ping => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client.call("system.ping", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Info => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client.call("system.info", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Bundle { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                BundleAction::Register { file } => {
                    let yaml = fs::read_to_string(&file)?;
                    client
                        .call("registry.register", json!({ "yaml": yaml }))
                        .await?
                }
                BundleAction::Import {
                    source,
                    name,
                    set_default,
                } => {
                    let sources = load_bundle_import_sources(&source)?;
                    let reg = SchemaRegistry::new();
                    let mut imported = Vec::new();
                    let mut errors = Vec::new();
                    for (origin, yaml) in sources {
                        match reg.validate_bundle_yaml(&yaml) {
                            Ok(_) => {
                                let r = client
                                    .call("registry.register", json!({ "yaml": yaml }))
                                    .await?;
                                if let Some(res) = r.get("result") {
                                    let bid = res["bundle_id"].as_str().unwrap_or("").to_string();
                                    let ver = res["version"].as_str().map(String::from);
                                    if let Some(ref nm) = name
                                        && !bid.is_empty()
                                    {
                                        let _ = client
                                            .call(
                                                "registry.rename",
                                                json!({ "bundle_id": bid, "version": ver, "name": nm }),
                                            )
                                            .await;
                                    }
                                    imported.push(json!({
                                        "source": origin,
                                        "bundle_id": bid,
                                        "version": ver,
                                    }));
                                } else {
                                    errors.push(json!({
                                        "source": origin,
                                        "error": r["error"],
                                    }));
                                }
                            }
                            Err(e) => {
                                errors.push(json!({
                                    "source": origin,
                                    "error": format!("validation failed: {e}"),
                                }));
                            }
                        }
                    }
                    let mut default_set: Option<String> = None;
                    if set_default
                        && imported.len() == 1
                        && let Some(bid) = imported[0]["bundle_id"].as_str()
                    {
                        let r = client
                            .call("registry.set_default", json!({ "bundle_id": bid }))
                            .await?;
                        default_set = r["result"]["default_bundle"].as_str().map(String::from);
                    }
                    json!({
                        "imported": imported,
                        "errors": errors,
                        "default_bundle": default_set,
                    })
                }
                BundleAction::Export {
                    bundle_id,
                    version,
                    out,
                } => {
                    let r = client
                        .call(
                            "registry.export",
                            json!({ "bundle_id": bundle_id, "version": version }),
                        )
                        .await?;
                    if let Some(yaml) = r["result"]["yaml"].as_str() {
                        if let Some(path) = out {
                            if let Some(parent) = path.parent()
                                && !parent.as_os_str().is_empty()
                            {
                                fs::create_dir_all(parent)?;
                            }
                            fs::write(&path, yaml)?;
                            json!({
                                "exported": true,
                                "bundle_id": r["result"]["bundle_id"],
                                "version": r["result"]["version"],
                                "path": path.display().to_string(),
                            })
                        } else if !cli.json {
                            print!("{yaml}");
                            return Ok(());
                        } else {
                            r
                        }
                    } else {
                        r
                    }
                }
                BundleAction::List => client.call("registry.list", json!({})).await?,
                BundleAction::Show { bundle_id, version } => {
                    client
                        .call(
                            "registry.get",
                            json!({ "bundle_id": bundle_id, "version": version }),
                        )
                        .await?
                }
                BundleAction::Rename {
                    bundle_id,
                    new_name,
                    version,
                } => {
                    client
                        .call(
                            "registry.rename",
                            json!({
                                "bundle_id": bundle_id,
                                "version": version,
                                "name": new_name,
                            }),
                        )
                        .await?
                }
                BundleAction::Delete {
                    bundle_id,
                    version,
                    force,
                } => {
                    client
                        .call(
                            "registry.delete",
                            json!({
                                "bundle_id": bundle_id,
                                "version": version,
                                "force": force,
                            }),
                        )
                        .await?
                }
                BundleAction::Clear { force } => {
                    client
                        .call("registry.clear", json!({ "force": force }))
                        .await?
                }
                BundleAction::SetDefault { bundle_id } => {
                    client
                        .call("registry.set_default", json!({ "bundle_id": bundle_id }))
                        .await?
                }
                BundleAction::ClearDefault => {
                    client
                        .call("registry.set_default", json!({ "bundle_id": Value::Null }))
                        .await?
                }
                BundleAction::GetDefault => client.call("registry.get_default", json!({})).await?,
                BundleAction::Validate { .. } => unreachable!(),
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Run { action } => {
            let mut client = if matches!(
                action,
                RunAction::List { .. } | RunAction::Artifacts { .. } | RunAction::ArtifactRead { .. }
            ) {
                connect_cli_or_seat(&runtime_dir).await?
            } else {
                ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?
            };
            let resp = match action {
                RunAction::Start {
                    bundle_id,
                    version,
                    inputs,
                    harness,
                } => {
                    let parsed = parse_kv_inputs(&inputs)?;
                    client
                        .call(
                            "bundle.start",
                            json!({
                                "bundle_id": bundle_id,
                                "version": version,
                                "inputs": parsed,
                                "harness_override": harness,
                            }),
                        )
                        .await?
                }
                RunAction::List { limit } => {
                    client.call("bundle.list", json!({ "limit": limit })).await?
                }
                RunAction::Get { run_id } => {
                    client.call("bundle.get", json!({ "run_id": run_id })).await?
                }
                RunAction::Artifacts { run_id } => {
                    client
                        .call("artifact.list", json!({ "run_id": run_id }))
                        .await?
                }
                RunAction::ArtifactRead { run_id, name } => {
                    client
                        .call("artifact.read", json!({ "run_id": run_id, "name": name }))
                        .await?
                }
                RunAction::Graph { run_id } => {
                    let resp = client
                        .call("bundle.graph.get", json!({ "run_id": run_id }))
                        .await?;
                    if !cli.json
                        && let Some(res) = resp.get("result")
                    {
                        println!(
                            "Bundle Graph: {}@{} [{}] (run={})",
                            res["bundle_id"].as_str().unwrap_or(""),
                            res["bundle_version"].as_str().unwrap_or(""),
                            res["run_status"].as_str().unwrap_or(""),
                            res["run_id"].as_str().unwrap_or(""),
                        );
                        if let Some(nodes) = res["nodes"].as_array() {
                            for n in nodes {
                                let br = n["branch_id"].as_str().unwrap_or("");
                                let label = if br.is_empty() {
                                    n["step_id"].as_str().unwrap_or("").to_string()
                                } else {
                                    format!("{}.{br}", n["step_id"].as_str().unwrap_or(""))
                                };
                                let act = n
                                    .get("live_activity")
                                    .filter(|v| !v.is_null())
                                    .map(|a| {
                                        format!(
                                            " [#{} {}: {}]",
                                            a["tool_seq"].as_u64().unwrap_or(0),
                                            a["tool_kind"].as_str().unwrap_or(""),
                                            a["tool_detail"].as_str().unwrap_or("")
                                        )
                                    })
                                    .unwrap_or_default();
                                println!(
                                    "  [{:<9}] {:<24} kind={:<8} seat={}{act}",
                                    n["status"].as_str().unwrap_or("").to_uppercase(),
                                    label,
                                    n["kind"].as_str().unwrap_or(""),
                                    n["seat_id"].as_str().unwrap_or("-")
                                );
                            }
                        }
                        if let Some(guards) = res["cycle_guards"].as_array()
                            && !guards.is_empty()
                        {
                            println!("Cycle Guards:");
                            for g in guards {
                                println!(
                                    "  {} --{}--> {} ({}/{}, on_exhausted={})",
                                    g["source_step_id"].as_str().unwrap_or(""),
                                    g["trigger"].as_str().unwrap_or(""),
                                    g["target_step_id"].as_str().unwrap_or(""),
                                    g["iterations"].as_i64().unwrap_or(0),
                                    g["max_iterations"].as_i64().unwrap_or(0),
                                    g["on_exhausted"].as_str().unwrap_or("")
                                );
                            }
                        }
                        return Ok(());
                    }
                    resp
                }
                RunAction::FinishStep {
                    run_id,
                    step_id,
                    note,
                } => {
                    client
                        .call(
                            "bundle.finish_step",
                            json!({
                                "run_id": run_id,
                                "step_id": step_id,
                                "note": note,
                            }),
                        )
                        .await?
                }
                RunAction::Cancel { run_id } => {
                    client
                        .call("bundle.cancel", json!({ "run_id": run_id }))
                        .await?
                }
                RunAction::Delete { run_id } => {
                    client
                        .call("bundle.delete", json!({ "run_id": run_id }))
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Seat {
            action:
                SeatAction::Delegate {
                    role,
                    tasks,
                    run_id,
                    seat_id,
                },
        } => {
            let eff_run_id = run_id
                .or_else(|| std::env::var("LATTICE_RUN_ID").ok())
                .filter(|s| !s.is_empty())
                .ok_or("missing --run-id (or LATTICE_RUN_ID)")?;
            let eff_seat_id = seat_id
                .or_else(|| std::env::var("LATTICE_SEAT_ID").ok())
                .filter(|s| !s.is_empty())
                .ok_or("missing --seat-id (or LATTICE_SEAT_ID)")?;
            let mut client = if let Ok(tok) = std::env::var("LATTICE_SEAT_TOKEN")
                && !tok.is_empty()
            {
                ControlClient::connect_adapter(&runtime_dir, &eff_seat_id, &tok).await?
            } else {
                ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?
            };
            let resp = client
                .call_with_timeout(
                    "seat.delegate",
                    json!({
                        "run_id": eff_run_id,
                        "parent_seat_id": eff_seat_id,
                        "role": role,
                        "tasks": tasks,
                    }),
                    std::time::Duration::from_secs(300),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Seat { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                SeatAction::List { run_id } => {
                    client.call("seat.list", json!({ "run_id": run_id })).await?
                }
                SeatAction::Get { seat_id } => {
                    client.call("seat.get", json!({ "seat_id": seat_id })).await?
                }
                SeatAction::Activity { seat_id } => {
                    client
                        .call("seat.activity", json!({ "seat_id": seat_id }))
                        .await?
                }
                SeatAction::Transcript { seat_id } => {
                    client
                        .call("seat.transcript.list", json!({ "seat_id": seat_id }))
                        .await?
                }
                SeatAction::Search { query, run } => {
                    client
                        .call(
                            "seat.transcript.query",
                            json!({ "query": query, "run_id": run }),
                        )
                        .await?
                }
                SeatAction::Swap { seat_id, to } => {
                    client
                        .call(
                            "seat.swap_harness",
                            json!({ "seat_id": seat_id, "to_harness": to }),
                        )
                        .await?
                }
                SeatAction::Takeover {
                    seat_id,
                    cols,
                    rows,
                } => {
                    client
                        .call(
                            "seat.open_live_tui",
                            json!({ "seat_id": seat_id, "cols": cols, "rows": rows }),
                        )
                        .await?
                }
                SeatAction::Shell { seat_id, cwd } => {
                    client
                        .call(
                            "seat.spawn_shell",
                            json!({
                                "seat_id": seat_id,
                                "cwd": cwd.map(|p| p.display().to_string())
                            }),
                        )
                        .await?
                }
                SeatAction::Delegate { .. } => unreachable!(),
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Escalation { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                EscalationAction::List { all } => {
                    let status = if all { Value::Null } else { json!("pending") };
                    client
                        .call("escalation.list", json!({ "status": status }))
                        .await?
                }
                EscalationAction::Respond {
                    record_id,
                    answer,
                    harness,
                } => {
                    client
                        .call(
                            "escalation.respond",
                            json!({
                                "record_id": record_id,
                                "answer": answer,
                                "harness_override": harness,
                            }),
                        )
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Approval { action } => {
            let mut client = connect_cli_or_seat(&runtime_dir).await?;
            let resp = match action {
                ApprovalAction::List { all } => {
                    let status = if all { Value::Null } else { json!("pending") };
                    client
                        .call("approval.list", json!({ "status": status }))
                        .await?
                }
                ApprovalAction::Create {
                    title,
                    bundle,
                    rationale,
                    suggestion,
                    run,
                } => {
                    let eff_run = run.or_else(|| {
                        std::env::var("LATTICE_RUN_ID")
                            .ok()
                            .filter(|s| !s.is_empty())
                    });
                    client
                        .call(
                            "approval.create",
                            json!({
                                "title": title,
                                "bundle_id": bundle,
                                "rationale": rationale,
                                "suggestion": suggestion,
                                "run_id": eff_run,
                            }),
                        )
                        .await?
                }
                ApprovalAction::Resolve {
                    record_id,
                    decision,
                    note,
                } => {
                    client
                        .call(
                            "approval.resolve",
                            json!({
                                "record_id": record_id,
                                "decision": decision,
                                "note": note,
                            }),
                        )
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Trace {
            action: TraceAction::List { run, bundle },
        } => {
            let mut client = connect_cli_or_seat(&runtime_dir).await?;
            let resp = client
                .call(
                    "trace.list",
                    json!({ "run_id": run, "bundle_id": bundle }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Metrics { bundle, run } => {
            let mut client = connect_cli_or_seat(&runtime_dir).await?;
            let resp = client
                .call(
                    "metrics.summary",
                    json!({ "run_id": run, "bundle_id": bundle }),
                )
                .await?;
            if resp.get("result").is_some() {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                // Backward-compatible fallback if daemon is older than metrics.summary
                let tr = client
                    .call(
                        "trace.list",
                        json!({ "run_id": run, "bundle_id": bundle }),
                    )
                    .await?;
                println!("{}", serde_json::to_string_pretty(&tr)?);
            }
        }
        Commands::Memory { action } => {
            let mut client = connect_cli_or_seat(&runtime_dir).await?;
            let resp = match action {
                MemoryAction::List {
                    scope,
                    scope_key,
                    kind,
                    limit,
                } => {
                    client
                        .call(
                            "memory.list",
                            json!({ "scope": scope, "scope_key": scope_key, "kind": kind, "limit": limit }),
                        )
                        .await?
                }
                MemoryAction::Search {
                    query,
                    scope,
                    scope_key,
                    kind,
                    limit,
                } => {
                    client
                        .call(
                            "memory.search",
                            json!({
                                "query": query,
                                "scope": scope,
                                "scope_key": scope_key,
                                "kind": kind,
                                "limit": limit,
                            }),
                        )
                        .await?
                }
                MemoryAction::Add {
                    scope,
                    scope_key,
                    kind,
                    title,
                    content,
                    tags,
                    importance,
                    pinned,
                } => {
                    let src_run = std::env::var("LATTICE_RUN_ID")
                        .ok()
                        .filter(|s| !s.is_empty());
                    client
                        .call(
                            "memory.add",
                            json!({
                                "scope": scope,
                                "scope_key": scope_key,
                                "category": kind,
                                "title": title,
                                "content": content,
                                "tags": tags,
                                "importance": importance,
                                "pinned": pinned,
                                "source_run_id": src_run,
                            }),
                        )
                        .await?
                }
                MemoryAction::Pin { memory_id, unpin } => {
                    client
                        .call(
                            "memory.pin",
                            json!({ "memory_id": memory_id, "pinned": !unpin }),
                        )
                        .await?
                }
                MemoryAction::Delete { memory_id } => {
                    client
                        .call("memory.delete", json!({ "memory_id": memory_id }))
                        .await?
                }
                MemoryAction::Prune => client.call("memory.prune", json!({})).await?,
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Schedule { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                ScheduleAction::List => client.call("schedule.list", json!({})).await?,
                ScheduleAction::Add {
                    name,
                    bundle,
                    cron,
                    inputs,
                    harness,
                    enable,
                    enable_scheduler,
                } => {
                    let mut map = serde_json::Map::new();
                    for kv in inputs {
                        if let Some((k, v)) = kv.split_once('=') {
                            map.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
                        }
                    }
                    if enable_scheduler {
                        let _ = client
                            .call(
                                "settings.update",
                                json!({ "cron_scheduler_enabled": true }),
                            )
                            .await;
                    }
                    client
                        .call(
                            "schedule.upsert",
                            json!({
                                "name": name,
                                "bundle_id": bundle,
                                "cron_expr": cron,
                                "enabled": enable,
                                "inputs": Value::Object(map),
                                "harness_override": harness,
                            }),
                        )
                        .await?
                }
                ScheduleAction::Enable { schedule_id } => {
                    client
                        .call(
                            "schedule.toggle",
                            json!({ "schedule_id": schedule_id, "enabled": true }),
                        )
                        .await?
                }
                ScheduleAction::Disable { schedule_id } => {
                    client
                        .call(
                            "schedule.toggle",
                            json!({ "schedule_id": schedule_id, "enabled": false }),
                        )
                        .await?
                }
                ScheduleAction::Delete { schedule_id } => {
                    client
                        .call("schedule.delete", json!({ "schedule_id": schedule_id }))
                        .await?
                }
                ScheduleAction::RunNow { schedule_id } => {
                    client
                        .call("schedule.run_now", json!({ "schedule_id": schedule_id }))
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Eval {
            action:
                EvalAction::Run {
                    bundle_id,
                    candidate,
                    auto_apply,
                },
        } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let cand_yaml = match candidate {
                Some(path) => Some(fs::read_to_string(path)?),
                None => None,
            };
            let resp = client
                .call(
                    "eval.run",
                    json!({
                        "bundle_id": bundle_id,
                        "candidate_yaml": cand_yaml,
                        "auto_apply": auto_apply,
                    }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Settings { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                SettingsAction::Get => client.call("settings.get", json!({})).await?,
                SettingsAction::Set {
                    theme,
                    orchestrator_harness,
                    orchestrator_model,
                    orchestrator_effort,
                    worker_harness,
                    animation,
                    default_bundle,
                    clear_default_bundle,
                } => {
                    if let Some(ref db) = default_bundle {
                        let check = client
                            .call("registry.set_default", json!({ "bundle_id": db }))
                            .await?;
                        if check.get("error").is_some() {
                            println!("{}", serde_json::to_string_pretty(&check)?);
                            return Ok(());
                        }
                    } else if clear_default_bundle {
                        let _ = client
                            .call("registry.set_default", json!({ "bundle_id": Value::Null }))
                            .await?;
                    }
                    let mut patch = Map::new();
                    if let Some(t) = theme {
                        patch.insert("theme".to_string(), json!(t));
                    }
                    if let Some(oh) = orchestrator_harness {
                        patch.insert("orchestrator_harness".to_string(), json!(oh));
                    }
                    if let Some(om) = orchestrator_model {
                        patch.insert("orchestrator_model".to_string(), json!(om));
                    }
                    if let Some(oe) = orchestrator_effort {
                        patch.insert("orchestrator_reasoning_effort".to_string(), json!(oe));
                    }
                    if let Some(wh) = worker_harness {
                        patch.insert("worker_harness_override".to_string(), json!(wh));
                    }
                    if let Some(a) = animation {
                        patch.insert("animation_mode".to_string(), json!(a));
                    }
                    if patch.is_empty() {
                        client.call("settings.get", json!({})).await?
                    } else {
                        client.call("settings.update", Value::Object(patch)).await?
                    }
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Endpoint { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                EndpointAction::List => client.call("endpoint.list", json!({})).await?,
                EndpointAction::Add {
                    id,
                    base_url,
                    label,
                    wire_api,
                    api_key_env,
                    provider_name,
                } => {
                    client
                        .call(
                            "endpoint.upsert",
                            json!({
                                "id": id,
                                "label": label.unwrap_or_else(|| id.clone()),
                                "base_url": base_url,
                                "wire_api": wire_api,
                                "api_key_env": api_key_env,
                                "provider_name": provider_name,
                            }),
                        )
                        .await?
                }
                EndpointAction::Delete { id } => {
                    client.call("endpoint.delete", json!({ "id": id })).await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Harness { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                HarnessAction::List => client.call("harness.list", json!({})).await?,
                HarnessAction::Add {
                    name,
                    provider,
                    auth,
                    endpoint,
                    model,
                    native_profile,
                    extra_args,
                } => {
                    let effective_auth = if endpoint.is_some() && auth == "subscription" {
                        "endpoint".to_string()
                    } else {
                        auth
                    };
                    client
                        .call(
                            "harness.upsert",
                            json!({
                                "name": name,
                                "provider": provider,
                                "auth_mode": effective_auth,
                                "endpoint_id": endpoint,
                                "model": model,
                                "native_profile": native_profile,
                                "extra_args": extra_args,
                            }),
                        )
                        .await?
                }
                HarnessAction::Delete { name } => {
                    client
                        .call("harness.delete", json!({ "name": name }))
                        .await?
                }
                HarnessAction::Models { name } => {
                    client
                        .call("harness.models", json!({ "name": name }))
                        .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Session { .. } => {
            unreachable!("session commands are handled by the fast bus.sock path");
        }
    }
    Ok(())
}

/// Loads one or more Agent Bundle YAML payloads from a local file, directory, stdin (`-`), or `http(s)://` URL.
fn load_bundle_import_sources(
    source: &str,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    if source == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        return Ok(vec![("stdin".to_string(), buf)]);
    }
    if source.starts_with("https://") || source.starts_with("http://") {
        let out = Command::new("curl")
            .args(["-fsSL", "--max-time", "20", source])
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("failed to fetch bundle from '{source}': {err}").into());
        }
        let yaml = String::from_utf8(out.stdout)?;
        return Ok(vec![(source.to_string(), yaml)]);
    }
    let path = Path::new(source);
    if !path.exists() {
        return Err(format!("bundle source not found: '{source}'").into());
    }
    if path.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(path)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.is_file()
                    && matches!(
                        p.extension().and_then(|e| e.to_str()),
                        Some("yaml" | "yml")
                    )
            })
            .collect();
        files.sort();
        if files.is_empty() {
            return Err(format!("no .yaml/.yml bundle files found in '{}'", path.display()).into());
        }
        let mut results = Vec::with_capacity(files.len());
        for f in files {
            results.push((f.display().to_string(), fs::read_to_string(&f)?));
        }
        return Ok(results);
    }
    Ok(vec![(path.display().to_string(), fs::read_to_string(path)?)])
}

fn print_session_rpc_result(resp: &Value) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(err) = resp.get("error") {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("rpc error");
        eprintln!("{}", serde_json::to_string_pretty(resp)?);
        return Err(msg.into());
    }
    let out = resp.get("result").unwrap_or(resp);
    println!("{}", serde_json::to_string_pretty(out)?);
    Ok(())
}

async fn connect_cli_or_seat(
    runtime_dir: &Path,
) -> Result<ControlClient, Box<dyn std::error::Error>> {
    if let (Ok(seat_id), Ok(seat_tok)) = (
        std::env::var("LATTICE_SEAT_ID"),
        std::env::var("LATTICE_SEAT_TOKEN"),
    ) && !seat_id.is_empty()
        && !seat_tok.is_empty()
    {
        return Ok(ControlClient::connect_adapter(runtime_dir, &seat_id, &seat_tok).await?);
    }
    Ok(ControlClient::connect_and_auth_cli(runtime_dir, "cli").await?)
}
