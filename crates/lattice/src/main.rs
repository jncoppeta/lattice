mod graph_widget;
mod theme;
mod tui;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Parser, Subcommand};
use lattice_adapters::LATTICE_ORCHESTRATOR_SKILL;
use lattice_core::PROTOCOL_VERSION;
use lattice_core::validate::SchemaRegistry;
use lattice_ipc::{ControlClient, default_runtime_dir};
use serde_json::{Map, Value, json};

#[derive(Parser)]
#[command(
    name = "lattice",
    version,
    about = "Lattice CLI & detachable TUI client (bare `lattice` auto-starts daemon + TUI)"
)]
struct Cli {
    #[arg(long, global = true)]
    runtime_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Coding harness to use if auto-starting latticed (codex | opencode | mock)
    #[arg(long, global = true)]
    orchestrator_harness: Option<String>,
    /// Do not auto-start latticed when attaching the TUI
    #[arg(long, global = true)]
    no_auto_start: bool,
    #[arg(long, global = true)]
    json: bool,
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
    /// Ask the Orchestrator matcher which registered Agent Bundle matches your goal (CON-05)
    Ask { request: String },
    /// Ping the running latticed daemon over control.sock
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
    /// Control session panes using Herdr-style w:t:p targeting (open, split, tell, ask, wait, attach, scroll, read, run...)
    Pane {
        #[command(subcommand)]
        action: PaneAction,
    },
    /// Manage local and remote OpenTunnel/SSH computers & connection recovery
    #[command(alias = "machine")]
    Machines {
        #[command(subcommand)]
        action: MachinesAction,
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
    /// Print CLI and IPC protocol versions
    Version,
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
    /// Open/create a new workspace with an initial tab and pane
    #[command(alias = "create", alias = "new")]
    Open {
        name: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        program: Option<String>,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Rename a workspace (by ID, position, or name)
    Rename { workspace: String, name: String },
    /// Move a workspace up or down
    Move { workspace: String, direction: String },
    /// Close and remove a workspace and its panes
    #[command(alias = "rm", alias = "delete")]
    Close { workspace: String },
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
        /// Workspace ID, 1-based index, or name (defaults to first workspace)
        workspace: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "sh")]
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
    /// Set tab pane layout (`single`, `split-h`, `split-v`)
    Layout { target: String, layout: String },
    /// Close and remove a tab (accepts `<workspace> <tab>` or `<w:t>`)
    #[command(alias = "rm", alias = "delete")]
    Close {
        workspace_or_target: String,
        tab: Option<String>,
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
    /// List all session panes with their w:t:p target coordinates, live harness, and status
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
        #[arg(long, default_value = "sh")]
        program: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Split an existing pane right or down with a new shell or harness
    Split {
        target: String,
        #[arg(long, default_value = "right")]
        direction: String,
        #[arg(long, default_value = "sh")]
        program: String,
        #[arg(long, default_value = "")]
        cwd: String,
        #[arg(long)]
        focus: bool,
        #[arg(long)]
        session: Option<String>,
    },
    /// Read visible screen output from a pane target (w:t:p)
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
        #[arg(long, default_value_t = 30000)]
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
        #[arg(long, default_value_t = 30000)]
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
    /// Send literal text to a pane target (w:t:p)
    SendText {
        target: String,
        text: String,
        /// Wrap text in bracketed paste markers (\x1b[200~...\x1b[201~)
        #[arg(long)]
        bracketed: bool,
        #[arg(long)]
        enter: bool,
    },
    /// Send named key presses (Enter, Shift+Enter, Escape, Tab, Up, Down, Ctrl+C, ...) to a pane target (w:t:p)
    SendKeys {
        target: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Run a command in a pane target (sends text + newline)
    Run { target: String, command: String },
    /// Resize a pane target's PTY dimensions
    Resize {
        target: String,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        rows: u16,
    },
    /// Rename a pane/tab by w:t:p target
    Rename { target: String, name: String },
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
    /// Swap two panes by target
    Swap { target_a: String, target_b: String },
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
    /// Close a pane (and kill its PTY) by w:t:p target
    #[command(alias = "rm", alias = "delete")]
    Close { target: String },
    /// Inspect live agent status (idle|working|blocked|done|error)
    Status { target: Option<String> },
}

#[derive(Subcommand)]
enum MachinesAction {
    /// List local and remote OpenTunnel/SSH machines with live connection status
    List,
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if cli.skill {
        print!("{LATTICE_ORCHESTRATOR_SKILL}");
        return Ok(());
    }
    let runtime_dir = cli.runtime_dir.unwrap_or_else(default_runtime_dir);

    let command = match cli.command {
        None | Some(Commands::Attach) => {
            return tui::run_tui(tui::TuiLaunchOptions {
                runtime_dir: tui::default_tui_runtime(Some(runtime_dir)),
                data_dir: cli.data_dir,
                orchestrator_harness: cli.orchestrator_harness,
                auto_start: !cli.no_auto_start,
            })
            .await;
        }
        Some(c) => c,
    };

    match command {
        Commands::Attach => unreachable!(),
        Commands::Version => {
            println!(
                "lattice {} (protocol={})",
                env!("CARGO_PKG_VERSION"),
                PROTOCOL_VERSION
            );
        }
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
        Commands::Ask { request } => {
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
        Commands::Workspace { action } => {
            let resp = match action {
                WorkspaceAction::List => {
                    call_session_rpc(&runtime_dir, "session.workspace.list", json!({})).await?
                }
                WorkspaceAction::Get { workspace } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.get",
                        json!({ "workspace_id": workspace }),
                    )
                    .await?
                }
                WorkspaceAction::Open {
                    name,
                    cwd,
                    program,
                    focus,
                    session,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.open",
                        json!({
                            "name": name,
                            "cwd": cwd,
                            "program": program,
                            "focus": focus,
                            "session_id": session,
                        }),
                    )
                    .await?
                }
                WorkspaceAction::Rename { workspace, name } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.rename",
                        json!({ "workspace_id": workspace, "name": name }),
                    )
                    .await?
                }
                WorkspaceAction::Move {
                    workspace,
                    direction,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.move",
                        json!({ "workspace_id": workspace, "direction": direction }),
                    )
                    .await?
                }
                WorkspaceAction::Close { workspace } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.close",
                        json!({ "workspace_id": workspace }),
                    )
                    .await?
                }
                WorkspaceAction::Focus {
                    workspace,
                    session,
                    all_viewers,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.workspace.focus",
                        json!({
                            "workspace_id": workspace,
                            "session_id": session,
                            "all_viewers": all_viewers,
                        }),
                    )
                    .await?
                }
            };
            print_session_rpc_result(&resp)?;
        }
        Commands::Tab { action } => {
            let resp = match action {
                TabAction::List { workspace } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.tab.list",
                        json!({ "workspace_id": workspace }),
                    )
                    .await?
                }
                TabAction::Get { target } => {
                    call_session_rpc(&runtime_dir, "session.tab.get", json!({ "target": target }))
                        .await?
                }
                TabAction::Open {
                    workspace,
                    name,
                    program,
                    cwd,
                    focus,
                    session,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.tab.open",
                        json!({
                            "workspace_id": workspace,
                            "name": name,
                            "program": program,
                            "cwd": cwd,
                            "focus": focus,
                            "session_id": session,
                        }),
                    )
                    .await?
                }
                TabAction::Rename {
                    workspace_or_target,
                    tab_or_name,
                    name,
                } => {
                    let params = match name {
                        Some(n) => json!({
                            "workspace_id": workspace_or_target,
                            "tab_id": tab_or_name,
                            "name": n,
                        }),
                        None => json!({
                            "workspace_id": "",
                            "tab_id": workspace_or_target,
                            "name": tab_or_name,
                        }),
                    };
                    call_session_rpc(&runtime_dir, "session.tab.rename", params).await?
                }
                TabAction::Move {
                    workspace,
                    tab,
                    direction,
                    to_workspace,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.tab.move",
                        json!({
                            "workspace_id": workspace,
                            "tab_id": tab,
                            "direction": direction,
                            "target_workspace_id": to_workspace,
                        }),
                    )
                    .await?
                }
                TabAction::Layout { target, layout } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.tab.layout",
                        json!({ "target": target, "layout": layout }),
                    )
                    .await?
                }
                TabAction::Close {
                    workspace_or_target,
                    tab,
                } => {
                    let params = match tab {
                        Some(t) => json!({ "workspace_id": workspace_or_target, "tab_id": t }),
                        None => json!({ "workspace_id": "", "tab_id": workspace_or_target }),
                    };
                    call_session_rpc(&runtime_dir, "session.tab.close", params).await?
                }
                TabAction::Focus {
                    target,
                    session,
                    all_viewers,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.tab.focus",
                        json!({
                            "target": target,
                            "session_id": session,
                            "all_viewers": all_viewers,
                        }),
                    )
                    .await?
                }
            };
            print_session_rpc_result(&resp)?;
        }
        Commands::Pane { action } => {
            let resp = match action {
                PaneAction::List => {
                    call_session_rpc(&runtime_dir, "session.pane.list", json!({})).await?
                }
                PaneAction::Get { target } => {
                    call_session_rpc(&runtime_dir, "session.pane.get", json!({ "target": target }))
                        .await?
                }
                PaneAction::Find {
                    harness,
                    state,
                    workspace,
                    cwd,
                    name,
                    query,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.find",
                        json!({
                            "harness": harness,
                            "state": state,
                            "workspace": workspace,
                            "cwd": cwd,
                            "name": name,
                            "query": query,
                        }),
                    )
                    .await?
                }
                PaneAction::Open {
                    target,
                    workspace,
                    tab,
                    program,
                    cwd,
                    focus,
                    session,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.open",
                        json!({
                            "target": target,
                            "workspace_id": workspace,
                            "tab_id": tab,
                            "program": program,
                            "cwd": cwd,
                            "focus": focus,
                            "session_id": session,
                        }),
                    )
                    .await?
                }
                PaneAction::Split {
                    target,
                    direction,
                    program,
                    cwd,
                    focus,
                    session,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.split",
                        json!({
                            "target": target,
                            "direction": direction,
                            "program": program,
                            "cwd": cwd,
                            "focus": focus,
                            "session_id": session,
                        }),
                    )
                    .await?
                }
                PaneAction::Read { target, lines } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.read",
                        json!({ "target": target, "lines": lines }),
                    )
                    .await?
                }
                PaneAction::Tell {
                    target,
                    message,
                    attach,
                    from,
                    raw,
                    no_enter,
                    expect,
                    if_state,
                } => {
                    if !attach.is_empty() {
                        call_session_rpc(
                            &runtime_dir,
                            "session.pane.attach",
                            json!({
                                "target": target,
                                "file_paths": attach,
                                "message": message,
                                "mode": "chat",
                                "submit": !no_enter,
                            }),
                        )
                        .await?
                    } else {
                        call_session_rpc(
                            &runtime_dir,
                            "session.pane.tell",
                            json!({
                                "target": target,
                                "message": message,
                                "from": from,
                                "raw": raw,
                                "submit": !no_enter,
                                "expect": expect,
                                "if_state": if_state,
                            }),
                        )
                        .await?
                    }
                }
                PaneAction::Ask {
                    target,
                    message,
                    attach,
                    r#match,
                    regex,
                    until,
                    timeout,
                } => {
                    if !attach.is_empty() {
                        let _ = call_session_rpc(
                            &runtime_dir,
                            "session.pane.attach",
                            json!({
                                "target": target,
                                "file_paths": attach,
                                "message": message,
                                "mode": "chat",
                                "submit": true,
                            }),
                        )
                        .await?;
                        call_session_rpc(
                            &runtime_dir,
                            "session.pane.wait",
                            json!({
                                "target": target,
                                "match": r#match,
                                "regex": regex,
                                "until": until,
                                "idle": r#match.is_none() && regex.is_none() && until.is_none(),
                                "timeout_ms": timeout,
                            }),
                        )
                        .await?
                    } else {
                        call_session_rpc(
                            &runtime_dir,
                            "session.pane.ask",
                            json!({
                                "target": target,
                                "message": message,
                                "match": r#match,
                                "regex": regex,
                                "until": until,
                                "timeout_ms": timeout,
                            }),
                        )
                        .await?
                    }
                }
                PaneAction::Wait {
                    target,
                    r#match,
                    regex,
                    until,
                    idle,
                    timeout,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.wait",
                        json!({
                            "target": target,
                            "match": r#match,
                            "regex": regex,
                            "until": until,
                            "idle": idle,
                            "timeout_ms": timeout,
                        }),
                    )
                    .await?
                }
                PaneAction::Broadcast {
                    dest,
                    message,
                    from,
                    raw,
                    no_enter,
                } => {
                    let is_list = dest.contains(',') || dest.contains(':');
                    let params = if is_list {
                        let targets: Vec<String> = dest
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        json!({
                            "targets": targets,
                            "message": message,
                            "from": from,
                            "raw": raw,
                            "submit": !no_enter,
                        })
                    } else {
                        json!({
                            "workspace": dest,
                            "message": message,
                            "from": from,
                            "raw": raw,
                            "submit": !no_enter,
                        })
                    };
                    call_session_rpc(&runtime_dir, "session.pane.broadcast", params).await?
                }
                PaneAction::Inbox { target, clear } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.inbox",
                        json!({ "target": target, "clear": clear }),
                    )
                    .await?
                }
                PaneAction::Attach {
                    target,
                    files,
                    message,
                    mode,
                    submit,
                } => {
                    let has_msg = message.as_ref().is_some_and(|m| !m.trim().is_empty());
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.attach",
                        json!({
                            "target": target,
                            "file_paths": files,
                            "message": message.unwrap_or_default(),
                            "mode": mode.unwrap_or_else(|| if has_msg { "chat".into() } else { "terminal".into() }),
                            "submit": submit || has_msg,
                        }),
                    )
                    .await?
                }
                PaneAction::Scroll {
                    target,
                    direction,
                    steps,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.scroll",
                        json!({ "target": target, "direction": direction, "steps": steps }),
                    )
                    .await?
                }
                PaneAction::SendText {
                    target,
                    text,
                    bracketed,
                    enter,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.send_text",
                        json!({
                            "target": target,
                            "text": text,
                            "bracketed": bracketed,
                            "enter": enter,
                        }),
                    )
                    .await?
                }
                PaneAction::SendKeys { target, keys } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.send_keys",
                        json!({ "target": target, "keys": keys }),
                    )
                    .await?
                }
                PaneAction::Run { target, command } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.run",
                        json!({ "target": target, "command": command }),
                    )
                    .await?
                }
                PaneAction::Resize { target, cols, rows } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.resize",
                        json!({ "target": target, "cols": cols, "rows": rows }),
                    )
                    .await?
                }
                PaneAction::Rename { target, name } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.rename",
                        json!({ "target": target, "name": name }),
                    )
                    .await?
                }
                PaneAction::Move {
                    target,
                    direction,
                    to_workspace,
                    index,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.move",
                        json!({
                            "target": target,
                            "direction": direction,
                            "target_workspace_id": to_workspace,
                            "index": index,
                        }),
                    )
                    .await?
                }
                PaneAction::Swap { target_a, target_b } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.swap",
                        json!({ "target": target_a, "other": target_b }),
                    )
                    .await?
                }
                PaneAction::Focus {
                    target,
                    session,
                    all_viewers,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.focus",
                        json!({
                            "target": target,
                            "session_id": session,
                            "all_viewers": all_viewers,
                        }),
                    )
                    .await?
                }
                PaneAction::Zoom { target, mode } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.zoom",
                        json!({ "target": target, "mode": mode }),
                    )
                    .await?
                }
                PaneAction::Clear { target } => {
                    call_session_rpc(&runtime_dir, "session.pane.clear", json!({ "target": target }))
                        .await?
                }
                PaneAction::Interrupt { target } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.interrupt",
                        json!({ "target": target }),
                    )
                    .await?
                }
                PaneAction::Kill { target, signal } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.kill",
                        json!({ "target": target, "signal": signal }),
                    )
                    .await?
                }
                PaneAction::Restart {
                    target,
                    program,
                    cwd,
                } => {
                    call_session_rpc(
                        &runtime_dir,
                        "session.pane.restart",
                        json!({ "target": target, "program": program, "cwd": cwd }),
                    )
                    .await?
                }
                PaneAction::Close { target } => {
                    call_session_rpc(&runtime_dir, "session.pane.close", json!({ "target": target }))
                        .await?
                }
                PaneAction::Status { target } => {
                    let params = match target {
                        Some(t) => json!({ "target": t }),
                        None => json!({}),
                    };
                    call_session_rpc(&runtime_dir, "session.pane.status", params).await?
                }
            };
            print_session_rpc_result(&resp)?;
        }
        Commands::Machines { action } => {
            let resp = match action {
                MachinesAction::List => {
                    call_session_rpc(&runtime_dir, "machines.list", json!({})).await?
                }
                MachinesAction::Status { id } => {
                    call_session_rpc(&runtime_dir, "machines.status", json!({ "id": id })).await?
                }
                MachinesAction::Reconnect { id } => {
                    call_session_rpc(&runtime_dir, "machines.reconnect", json!({ "id": id })).await?
                }
                MachinesAction::Rename { id, label } => {
                    call_session_rpc(
                        &runtime_dir,
                        "machines.rename",
                        json!({ "id": id, "label": label }),
                    )
                    .await?
                }
                MachinesAction::Remove { id } => {
                    call_session_rpc(&runtime_dir, "machines.remove", json!({ "id": id })).await?
                }
            };
            print_session_rpc_result(&resp)?;
        }
        Commands::Presence => {
            let resp = call_session_rpc(&runtime_dir, "presence.list", json!({})).await?;
            print_session_rpc_result(&resp)?;
        }
        Commands::Devices { action } => {
            let resp = match action {
                DevicesAction::List => {
                    call_session_rpc(&runtime_dir, "devices.list", json!({})).await?
                }
                DevicesAction::Pair => {
                    call_session_rpc(&runtime_dir, "devices.pair", json!({})).await?
                }
                DevicesAction::Cancel { id } => {
                    call_session_rpc(&runtime_dir, "devices.cancel", json!({ "id": id })).await?
                }
                DevicesAction::Rename { id, label } => {
                    call_session_rpc(
                        &runtime_dir,
                        "devices.rename",
                        json!({ "id": id, "label": label }),
                    )
                    .await?
                }
                DevicesAction::Revoke { id } => {
                    call_session_rpc(&runtime_dir, "devices.revoke", json!({ "id": id })).await?
                }
            };
            print_session_rpc_result(&resp)?;
        }
        Commands::Batch { ops_json } => {
            let raw = match ops_json {
                Some(s) => s,
                None => {
                    let mut buf = String::new();
                    std::io::stdin().read_to_string(&mut buf)?;
                    buf
                }
            };
            let ops: Value = serde_json::from_str(raw.trim())?;
            let resp = call_session_rpc(&runtime_dir, "session.batch", json!({ "ops": ops })).await?;
            print_session_rpc_result(&resp)?;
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

async fn call_session_rpc(
    runtime_dir: &Path,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    // Prefer bus.sock (sub-ms, full Herdr+Ovis+WebUI feature parity, instant live WebUI push sync).
    let bus_sock = runtime_dir.join("bus.sock");
    if let Ok(stream) = UnixStream::connect(&bus_sock).await {
        let (read_half, mut write_half) = stream.into_split();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut wire = serde_json::to_string(&req)?;
        wire.push('\n');
        write_half.write_all(wire.as_bytes()).await?;
        write_half.flush().await?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n > 0 {
            let parsed: Value = serde_json::from_str(line.trim())?;
            return Ok(parsed);
        }
    }

    // Headless fallback: talk directly to latticed over control.sock
    let mut client = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await?;
    Ok(client.call(method, params).await?)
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
