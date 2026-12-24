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

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use lattice_core::validate::SchemaRegistry;
use lattice_ipc::{ControlClient, default_runtime_dir};
use serde_json::{Map, Value, json};

/// Default Lattice port for both sides: the Web UI listens on it, the CLI's
/// host API listens on it, and remote connections forward to it (ADR-0022).
/// 3478 is the STUN/TURN port, which outbound firewalls almost never block.
const DEFAULT_LATTICE_PORT: u16 = 3478;
/// Default split-mode local Hub mTLS port when `mtls.json` is not present.
const DEFAULT_MTLS_PORT: u16 = 3479;
/// Maximum PEM file size allowed for per-machine mTLS certificate uploads (128 KiB).
const MAX_MTLS_UPLOAD_PEM_BYTES: u64 = 128 * 1024;

const LATTICE_CLI_SKILL: &str = include_str!("../../../skills/lattice/SKILL.md");

#[derive(Parser)]
#[command(
    name = "lattice",
    version,
    about = "Lattice CLI, interactive TUI, and background daemon in one binary.",
    long_about = "\
Lattice — Multi-Machine Terminal Multiplexer, Agent Bus, Task DAGs & Native Tailcat Tunnel.

  Bare `lattice` opens the interactive TUI in TUI-only mode (local Unix sockets only; zero ports).
  `lattice daemon start` defaults to unprivileged Tailcat transport on port 3478 (never binds port 22).
  Pass `--json` on CLI queries for machine-readable output, or `--skill` for the full agent manual.",
    after_help = "\
QUICK START:
  lattice                                           Open TUI in TUI-only mode (Unix sockets only, zero ports)
  lattice --tui-only                                Force local-only TUI view (hides existing host peers)
  lattice --skill                                   Print the complete agent CLI manual (SKILL.md)

DAEMON & TRANSPORTS (mutually exclusive — never auto-starts port 22):
  lattice daemon start [--port 3478]                Start daemon with Tailcat transport (default, unprivileged)
  lattice daemon start --ssh [--port 3478]          Start daemon with SSH loopback host API (Tailcat off)
  lattice daemon start --tui-only                   Start daemon on local Unix sockets only (zero ports)
  lattice daemon status | stop | version            Inspect active transport/health, stop, or print versions

TAILCAT KEYS & REMOTE ACCESS (default unprivileged port 3478):
  lattice tailcat setkey --seed <secret>            Pre-derive deterministic tunnel key (no random generation)
  lattice tailcat serve [--seed <secret>]           Daemon + host API + Tailcat; prints stable tc... address
QUICK START (4 super-options):
  lattice up                                              Start Lattice (Tailcat)
  lattice up --self-hosted <url>                          Start with private DERP (fail-shut)
  lattice up secure                                       Max security (PQC mTLS + pair-once)
  lattice up secure --self-hosted <url>                   Max security + private DERP (fail-shut)
  lattice join <name> <tc...> [--self-hosted] [--mtls-bundle]  Join a remote machine in one command
  lattice stop                                            Stop all local Lattice services

  lattice tailcat serve --key-file <path>           Load pre-provisioned Tailcat key JSON from explicit path
  lattice tailcat join <label> <tc...>              Connect a remote Tailcat host to this Web UI
  lattice host start | status | stop [--port N]     Daemon + loopback host API for SSH port-forwarding

AGENTS, DAGS, WATCHES & FILES (add --json for structured agent output):
  lattice agents | whoami | find <query>            Discover live agents across local & connected hosts
  lattice ask | tell | reply | read <target>        Message or inspect agents (m:w:t:p or label@machine)
  lattice dag set | use | start | pass | rework     Manage live per-pane task DAGs (lattice.dag/v1)
  lattice watch start | status | stop               Idle-gated repeating goal watches / loops
  lattice upload | download <path>                  Transfer files up to 512 MiB to local/remote hosts
  lattice harness detect | list                     Detect installed coding harnesses on this host
  lattice queue push | pull | ack | nack | work     Built-in zero-dep durable job queue (priorities, delays, DLQ)
  lattice vault set | list | meta | delete          Write-only ChaCha20-Poly1305 secret & TLS cert vault (no read/decrypt)
  lattice adapter create | call | list | cursor     Outbound REST/GraphQL/Protobuf + mTLS adapter service -> queue
  lattice loop create | list | run | logs | status  Native background loops (queue, adapter poll, file/agent watch)
  lattice webhook create | list | test | status     Inbound HMAC/Bearer webhooks -> filter/transform/route -> queue
  lattice flow apply | list | get | delete          One-shot declarative YAML/JSON automation flow compiler
  lattice msg send | inbox | ack | reply | list     Durable queued agent-to-agent messaging (local & multi-machine)
  lattice tls init | issue | enable | rotate        Zero-CVE pure-Rust TLS 1.3 mTLS PKI & zero-downtime cert rotation
  lattice policy list | set <feat> on|off | reset   Local-only Mesh RBAC boolean exposure toggles (17 features)
  lattice orchestrator harnesses | switch <h>       Inspect or switch Orchestrator Seat harness
  lattice doctor [--json]                           Full health check (daemon, mTLS, webhooks, Tailcat, harnesses)

SHELL TAB AUTOCOMPLETE:
  lattice completions --install                     Auto-install completions for your current shell
  lattice completions bash | zsh | fish             Print shell completion script to stdout"
)]
struct Cli {
    /// Runtime directory holding daemon/session sockets (control.sock, pty.sock, bus.sock)
    #[arg(long, global = true, hide_short_help = true, help_heading = "Connection & Runtime")]
    runtime_dir: Option<PathBuf>,
    /// Explicit Unix socket path override (env: LATTICE_BUS_SOCKET / LATTICE_SOCKET)
    #[arg(long, global = true, hide_short_help = true, help_heading = "Connection & Runtime")]
    socket: Option<PathBuf>,
    /// Named Lattice session/instance (env: LATTICE_SESSION)
    #[arg(long, global = true, hide_short_help = true, help_heading = "Connection & Runtime")]
    session: Option<String>,
    /// Forward workspace/tab/pane/batch commands to a saved remote SSH or Tailcat machine
    #[arg(long, global = true, hide_short_help = true, help_heading = "Connection & Runtime")]
    machine: Option<String>,
    /// Port this computer's Web UI / host API listens on (default 3478; env: LATTICE_WEB_PORT)
    #[arg(long, global = true, hide_short_help = true, env = "LATTICE_WEB_PORT", default_value_t = DEFAULT_LATTICE_PORT, help_heading = "Connection & Runtime")]
    web_port: u16,
    /// Daemon data directory (Fjall LSM state, runs, worktrees) used when auto-starting
    #[arg(long, global = true, hide_short_help = true, help_heading = "Startup & Mode")]
    data_dir: Option<PathBuf>,
    /// Coding harness for the Orchestrator Seat when auto-starting (codex | opencode | claude | agy | grok | cursor-agent | mock | <profile>)
    #[arg(long, global = true, hide_short_help = true, help_heading = "Startup & Mode")]
    orchestrator_harness: Option<String>,
    /// Do not auto-start the bundled daemon when attaching the TUI
    #[arg(long, global = true, hide_short_help = true, help_heading = "Startup & Mode")]
    no_auto_start: bool,
    /// Force strict local-only TUI view (default for bare `lattice` auto-start; also hides existing host peers)
    #[arg(long, alias = "local-only", global = true, hide_short_help = true, help_heading = "Startup & Mode")]
    tui_only: bool,
    /// Print machine-readable JSON output
    #[arg(long, global = true, help_heading = "Output")]
    json: bool,
    /// Print the authoritative Lattice agent skill manual (SKILL.md) and exit
    #[arg(long, help_heading = "Output")]
    skill: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum UpPreset {
    /// Max security: auto-init PKI + fail-shut PQC mTLS + pair-once + single-controller lock
    Secure,
}

#[derive(Subcommand)]
enum Commands {
    /// Attach the detachable interactive Ratatui TUI (Orchestrator Chat + Live 2D Visual Graph)
    Attach,
    /// Interact with the persistent coding-harness Orchestrator Seat (codex | opencode | claude | agy | grok | cursor-agent | mock)
    Orchestrator {
        #[command(subcommand)]
        action: OrchestratorAction,
    },
    /// Run a full local health & capability check (daemon, transport, Tailcat, installed harnesses, clipboard, git)
    Doctor,
    /// Check for updates or safely self-upgrade Lattice CLI & daemon (with automatic rollback on failure)
    Upgrade {
        /// Only check if a newer release or origin/main commit is available (do not install)
        #[arg(long)]
        check: bool,
        /// Force reinstall even when already up to date
        #[arg(long)]
        force: bool,
        /// Build from local git source checkout instead of downloading a GitHub release asset
        #[arg(long)]
        from_source: bool,
        /// Allow building from a local git checkout that has uncommitted changes
        #[arg(long)]
        allow_dirty: bool,
        /// Do not restart lattice.service after swapping the binary
        #[arg(long)]
        no_restart: bool,
        /// Override local git repository checkout directory
        #[arg(long)]
        repo_dir: Option<PathBuf>,
        /// Override target binary path (defaults to ~/.local/bin/lattice)
        #[arg(long)]
        target_bin: Option<PathBuf>,
        /// Roll back to the previous ~/.local/bin/lattice.bak backup binary
        #[arg(long)]
        rollback: bool,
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
    #[command(alias = "send")]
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
    /// Expose or join Lattice hosts over Tailcat (default unprivileged transport on port 3478)
    #[command(
        alias = "tc",
        after_help = "\
EXAMPLES:
  lattice tailcat setkey --seed <secret>            Pre-derive deterministic key (no random generation)
  lattice tailcat setkey --private-key privkey:...  Import an explicit WireGuard private key (+ optional --preshared-key)
  lattice tailcat serve                             Daemon + host API (127.0.0.1:3478) + Tailcat; prints tc...
  lattice tailcat serve --seed <secret>             Serve using a deterministic key derived from <secret>
  lattice tailcat serve --key-file <path>           Serve using a pre-provisioned key JSON file
  lattice tailcat serve --port 4000                 Expose unprivileged port 4000 (rejects privileged port 22)
  lattice tailcat status                            Show Tailcat status and tc... address
  lattice tailcat join <label> <tc...>              Connect a remote Tailcat host to this Web UI"
    )]
    Tailcat {
        #[command(subcommand)]
        action: TailcatAction,
    },
    /// Generate or install shell tab-completion scripts (bash, zsh, fish, powershell, elvish)
    #[command(
        alias = "completion",
        after_help = "\
EXAMPLES:
  lattice completions --install                Auto-detect $SHELL and install tab completions
  lattice completions bash --install           Install Bash completion into ~/.local/share/bash-completion/completions/lattice
  lattice completions zsh --install            Install Zsh completion into ~/.zfunc/_lattice
  lattice completions fish --install           Install Fish completion into ~/.config/fish/completions/lattice.fish
  eval \"$(lattice completions bash)\"           Enable Bash completions in the current shell immediately"
    )]
    Completions {
        /// Target shell (bash | zsh | fish | powershell | elvish; auto-detected from $SHELL when --install is set)
        shell: Option<Shell>,
        /// Install the completion script into your user shell completions directory
        #[arg(long)]
        install: bool,
    },
    /// Start Lattice on this machine
    #[command(
        alias = "start",
        before_help = "\
MODES:
  lattice up                                  Start Lattice (Tailcat)
  lattice up --self-hosted <url>              Start with private DERP (fail-shut)
  lattice up secure                           Max security (PQC mTLS + pair-once)
  lattice up secure --self-hosted <url>       Max security + private DERP (fail-shut)"
    )]
    Up {
        /// Optional preset: `secure` (auto PKI, fail-shut PQC mTLS, pair-once, 1 controller)
        #[arg(value_enum)]
        mode: Option<UpPreset>,
        /// Self-hosted DERP server (URL, host[:port], or saved name; strict fail-shut)
        #[arg(
            long = "self-hosted",
            alias = "derp",
            alias = "tailcat-hosted",
            env = "LATTICE_TAILCAT_DERP",
            hide_env = true,
            value_name = "URL"
        )]
        self_hosted: Option<String>,
        /// Host loopback port (default: 3478)
        #[arg(long, value_name = "PORT", help_heading = "Advanced Options")]
        port: Option<u16>,
        /// CA PEM file for a custom self-hosted DERP server
        #[arg(long = "ca", alias = "derp-ca", env = "LATTICE_TAILCAT_DERP_CA", hide_env = true, value_name = "FILE", help_heading = "Advanced Options")]
        ca: Option<PathBuf>,
        /// Pinned 64-hex SHA-256 cert fingerprint for a custom DERP server
        #[arg(long = "pin", alias = "derp-pin", env = "LATTICE_TAILCAT_DERP_PIN", hide_env = true, value_name = "SHA256", help_heading = "Advanced Options")]
        pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long = "derp-key", env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true, value_name = "KEY", help_heading = "Advanced Options")]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long = "derp-key-file", value_name = "FILE", hide_short_help = true, help_heading = "Advanced Options")]
        derp_key_file: Option<PathBuf>,
        /// Force strict DERP relay-only privacy mode (no STUN, no UDP hole-punching, hides peer public IPs)
        #[arg(long = "relay-only", env = "LATTICE_TAILCAT_RELAY_ONLY", hide_env = true, hide_short_help = true, help_heading = "Advanced Options")]
        relay_only: bool,
        /// Auto-stop after duration (e.g. 2h, 30m)
        #[arg(long, value_name = "DUR", help_heading = "Advanced Options")]
        ttl: Option<String>,
        /// Tailcat key name (default: lattice)
        #[arg(long, default_value = "lattice", value_name = "NAME", help_heading = "Advanced Options")]
        key: String,
        /// Enable fail-shut TLS 1.3 PQC mTLS (shorthand: `lattice up secure`)
        #[arg(long, hide = true)]
        mtls: bool,
        /// Explicit mTLS port override
        #[arg(long, value_name = "PORT", hide_short_help = true, help_heading = "Advanced Options")]
        mtls_port: Option<u16>,
        /// Client cert label (CN=lattice-ui-<label>)
        #[arg(long, default_value = "webui", value_name = "NAME", hide_short_help = true, help_heading = "Advanced Options")]
        label: String,
        /// Encrypt the generated `ltmtls1:...` client cert bundle with a passphrase
        #[arg(long, value_name = "PASS", hide_short_help = true, help_heading = "Advanced Options")]
        passphrase: Option<String>,
        /// Rotate Tailcat identity key and generate a new address
        #[arg(long, hide_short_help = true, help_heading = "Advanced Options")]
        regenerate: bool,
        /// Apply a named security profile (work | homelab | lockdown | ...)
        #[arg(long, env = "LATTICE_PROFILE", value_name = "NAME", hide_short_help = true, help_heading = "Advanced Options")]
        profile: Option<String>,
        /// First-UI pairing window (default: 5m; 0 disables)
        #[arg(long, default_value = "5m", value_name = "DUR", hide_short_help = true, help_heading = "Advanced Options")]
        pair_window: String,
        /// Allow pairing multiple UIs (ignored by `secure`)
        #[arg(long, hide_short_help = true, help_heading = "Advanced Options")]
        allow_multi_pair: bool,
        /// Max concurrent remote controllers (ignored by `secure`)
        #[arg(long, default_value_t = 1, value_name = "N", hide_short_help = true, help_heading = "Advanced Options")]
        max_remote_controllers: u32,
        /// Explicit DERP relay mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE", value_name = "MODE", hide = true)]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id override
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER", value_name = "NAME", hide = true)]
        derp_server: Option<String>,
    },
    /// Join a remote Lattice computer in one command
    #[command(
        before_help = "\
EXAMPLES:
  lattice join prod tc...
  lattice join prod tc... --self-hosted https://derp.example.com:8443
  lattice join prod tc... --mtls-bundle ltmtls1:...
  lattice join prod tc... --self-hosted https://derp.example.com:8443 --mtls-bundle ltmtls1:..."
    )]
    Join {
        /// Friendly name for this computer (e.g. prod, gpu-box, laptop)
        name: String,
        /// Remote Tailcat address (`tc...`, printed by `lattice up`)
        address: String,
        /// Self-hosted DERP server (URL, host[:port], or saved name; strict fail-shut)
        #[arg(
            long = "self-hosted",
            alias = "derp",
            alias = "tailcat-hosted",
            env = "LATTICE_TAILCAT_DERP",
            hide_env = true,
            value_name = "URL"
        )]
        self_hosted: Option<String>,
        /// Copy-pasted `ltmtls1:...` client cert bundle (printed by `lattice up secure`)
        #[arg(long = "mtls-bundle", alias = "bundle", alias = "cert", value_name = "BUNDLE")]
        mtls_bundle: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long = "derp-key", env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true, value_name = "KEY")]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long = "derp-key-file", value_name = "FILE", hide_short_help = true, help_heading = "Advanced Options")]
        derp_key_file: Option<PathBuf>,
        /// Force strict DERP relay-only privacy mode (no STUN, no UDP hole-punching, hides peer public IPs)
        #[arg(long = "relay-only", env = "LATTICE_TAILCAT_RELAY_ONLY", hide_env = true, hide_short_help = true, help_heading = "Advanced Options")]
        relay_only: bool,
        /// Passphrase if `--mtls-bundle` was encrypted
        #[arg(long, value_name = "PASS", hide_short_help = true, help_heading = "Advanced Options")]
        passphrase: Option<String>,
        /// CA PEM file for a custom self-hosted DERP server
        #[arg(long = "ca", alias = "derp-ca", env = "LATTICE_TAILCAT_DERP_CA", hide_env = true, value_name = "FILE", hide_short_help = true, help_heading = "Advanced Options")]
        ca: Option<PathBuf>,
        /// Pinned 64-hex SHA-256 cert fingerprint for a custom DERP server
        #[arg(long = "pin", alias = "derp-pin", env = "LATTICE_TAILCAT_DERP_PIN", hide_env = true, value_name = "SHA256", hide_short_help = true, help_heading = "Advanced Options")]
        pin: Option<String>,
        /// Remote host port override (default: 3478, or embedded port from `--mtls-bundle`)
        #[arg(long, value_name = "PORT", hide_short_help = true, help_heading = "Advanced Options")]
        remote_port: Option<u16>,
    },
    /// Shut down everything Lattice on this system (Web UI / host API, Tailcat serve, and daemon)
    #[command(
        alias = "down",
        after_help = "\
EXAMPLES:
  lattice stop                   Stop all Lattice services on this system (Web UI/host, Tailcat, daemon)
  lattice stop --force           Force-kill any unresponsive local Lattice processes immediately
  lattice stop --json            Machine-readable shutdown summary
  lattice host stop              Stop only the host API (daemon keeps running)
  lattice daemon stop            Stop only the daemon"
    )]
    Stop {
        /// Send SIGKILL immediately instead of waiting for graceful shutdown
        #[arg(long, short = 'f')]
        force: bool,
    },
    /// Manage the loopback host API for SSH remotes (unprivileged port 3478; never binds port 22)
    #[command(
        after_help = "\
EXAMPLES:
  lattice host start [--port 3478]       Start daemon (--tui-only) + loopback host API on 127.0.0.1:<port>
  lattice host status [--port 3478]      Check daemon and loopback host API health
  lattice host stop                      Stop only the host API (daemon keeps running; use `lattice stop` to stop everything)

NOTE: Privileged port 22 and ports < 1024 (non-root) are rejected. SSH remotes forward to 127.0.0.1:<port>."
    )]
    Host {
        #[command(subcommand)]
        action: Option<HostAction>,
    },
    /// Manage the bundled Lattice daemon (`start [--tailcat|--ssh|--tui-only]`, `stop`, `status`, `version`)
    #[command(disable_help_flag = true)]
    Daemon {
        /// Arguments passed to the daemon (run `lattice daemon --help` or `lattice daemon start --help`)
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
    /// Idle-gated repeating/staged goal prompts for long-running pane agents (`watch`)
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
    /// Request a secret/passphrase out-of-band via the Lattice Web UI modal (pkexec/askpass style)
    #[command(alias = "askpass")]
    SecretPrompt {
        /// Optional positional prompt text (compatible with POGO_ASKPASS / SSH_ASKPASS / SUDO_ASKPASS)
        prompt_arg: Option<String>,
        /// Modal title (e.g. "Pogo Passphrase Request")
        #[arg(long)]
        title: Option<String>,
        /// Prompt text shown above the masked input
        #[arg(long)]
        prompt: Option<String>,
        /// Secondary hint line (e.g. minimum passphrase length)
        #[arg(long)]
        hint: Option<String>,
        /// Target file or resource label (e.g. ".env.enc")
        #[arg(long)]
        file: Option<String>,
        /// Prompt kind: open | new | confirm | password
        #[arg(long, default_value = "password")]
        kind: String,
        /// Program requesting the secret (defaults to parent process name)
        #[arg(long)]
        program: Option<String>,
        /// Timeout in seconds before cancelling (1..600)
        #[arg(long, default_value_t = 120)]
        timeout: u64,
        /// Fail immediately (exit 2) if no Lattice Web UI viewer is connected
        #[arg(long)]
        require_viewer: bool,
        /// Probe status only (prints JSON {ok, viewers, pending}; exit 0 if viewers > 0 else 2)
        #[arg(long)]
        status: bool,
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
    /// Native zero-overhead Rust MCP server (stdio OR auto-install across all coding harnesses)
    Mcp {
        /// Optional management subcommand (`install`, `uninstall`, `status`); omit to run stdio MCP server
        #[command(subcommand)]
        action: Option<McpAction>,
        /// Tool surface mode: `full` (all tools) or `team` (6 focused semantic multi-lane team messaging tools)
        #[arg(long, default_value = "full")]
        mode: String,
        /// Explicit caller seat ID (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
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
    /// Ultra-fast native coding-harness lifecycle hooks (zero-PTY inbox delivery)
    Hook {
        #[command(subcommand)]
        action: HookAction,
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
    /// Query, ingest, enable/disable, prune, and forward native OTel traces across coding harnesses
    #[command(alias = "tracing")]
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
    /// Built-in zero-dependency durable job queue service (priorities, delays, leases, backoff, DLQ, multi-machine)
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Write-only AEAD encrypted secret & TLS certificate vault (load secrets/certs; never decryptable via CLI/RPC)
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// Outbound REST / GraphQL / Protobuf API adapter service (Vault auth + mTLS certs + JSON Schema -> Queue)
    Adapter {
        #[command(subcommand)]
        action: ApiAdapterAction,
    },
    /// Native background automation loops (queue_consumer, adapter_poll, file_watch, agent_watch)
    Loop {
        #[command(subcommand)]
        action: LoopAction,
    },
    /// Inbound HTTP webhooks (HMAC-SHA256 / Bearer / Header auth -> filter / transform / route -> Queue)
    Webhook {
        #[command(subcommand)]
        action: WebhookAction,
    },
    /// Declarative one-shot YAML/JSON automation flow compiler (queues + adapters + webhooks + loops)
    Flow {
        #[command(subcommand)]
        action: FlowAction,
    },
    /// Durable multi-lane agent-to-agent messaging (send, inbox, wait, reply, peers, whoami)
    #[command(
        after_help = "QUICK START (multi-lane agent messaging):\n  lattice msg whoami                                 See your identity & online teammates\n  lattice msg peers                                  List live teammates, states & unread counts\n  lattice msg send <name> \"<text>\" --lane <topic>   Send structured message on an isolated lane\n  lattice msg wait --timeout-ms 30000                Zero-polling event-driven wait (<1ms wakeup)\n  lattice msg inbox --ack                            Read & acknowledge unread messages by lane\n  lattice msg reply <msg_id> \"<text>\"               Reply on the exact sender's lane & thread\n\nPass --json before `msg` for clean unwrapped JSON output."
    )]
    Msg {
        #[command(subcommand)]
        action: MsgAction,
    },
    /// Zero-CVE pure-Rust TLS 1.3 mTLS PKI management (init, issue, import, enable, disable, rotate, status)
    Tls {
        #[command(subcommand)]
        action: TlsAction,
    },
    /// Manage local-only Mesh RBAC boolean exposure toggles (list, status, set, reset, profile)
    Policy {
        #[command(subcommand)]
        action: PolicyAction,
    },
    /// Manage named scenario security & permission profiles (list, show, apply, save, delete)
    #[command(alias = "profiles")]
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Emergency one-command panic switch: disable all 17 Mesh RBAC toggles, sever remote tunnels, evict controllers, and log CRITICAL audit event
    Lockdown {
        /// Also revoke all paired Tailcat client peer identities in peers.json
        #[arg(long)]
        revoke_peers: bool,
        /// Also rotate the local Tailcat identity keypair
        #[arg(long)]
        rotate_keys: bool,
        /// Optional incident reason recorded in the hash-chained audit log
        #[arg(long)]
        reason: Option<String>,
    },
    /// Inspect and cryptographically verify the tamper-evident hash-chained security audit log
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Inspect and live-test zero-CVE native OS sandboxing (Linux bwrap/Landlock/seccomp, macOS Seatbelt)
    Sandbox {
        #[command(subcommand)]
        action: SandboxAction,
    },
    /// Inspect or update persistent Lattice settings (theme, harnesses, default bundle, animation)
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
    /// Manage reusable machine-local inference endpoints (e.g. Ollama, custom gateways)
    Endpoint {
        #[command(subcommand)]
        action: EndpointAction,
    },
    /// Manage named coding harness profiles (provider + subscription vs endpoint combo, e.g. codex-local)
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
        /// Unique endpoint ID (e.g. ollama, local-gw)
        id: String,
        /// Base URL of the inference endpoint (e.g. https://gateway.example.com/v1)
        #[arg(long)]
        base_url: String,
        /// Friendly display label
        #[arg(long)]
        label: Option<String>,
        /// Wire API format: responses | chat | anthropic | opencode
        #[arg(long, default_value = "responses")]
        wire_api: String,
        /// Environment variable name holding the API key/token (e.g. GATEWAY_API_KEY)
        #[arg(long)]
        api_key_env: Option<String>,
        /// Optional provider prefix (e.g. OpenCode provider name like 'local-gw')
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
    /// Detect all coding/AI agent harnesses installed on this machine (with binary paths & capabilities)
    #[command(alias = "scan")]
    Detect,
    /// Add or update a named harness + auth/endpoint profile (e.g. codex-local, claude-work)
    Add {
        /// Custom profile name (e.g. codex-local, opencode-local, claude-sub)
        name: String,
        /// Underlying coding harness provider: codex | opencode | claude | agy | grok | cursor-agent | gemini | amp | aider | goose | mock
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
        /// Default coding harness for Seat Agents (must be installed locally; 'auto' clears)
        #[arg(long)]
        seat_default_harness: Option<String>,
        /// Default model ID for Seat Agents ('default' clears)
        #[arg(long)]
        seat_default_model: Option<String>,
        /// Comma-separated allowlist of harnesses Seat Agents may use on this machine ('all' clears)
        #[arg(long)]
        seat_allowed_harnesses: Option<String>,
        #[arg(long)]
        animation: Option<String>,
        #[arg(long)]
        default_bundle: Option<String>,
        #[arg(long)]
        clear_default_bundle: bool,
        /// Enable/disable semantic memory recall (true | false)
        #[arg(long)]
        semantic_memory: Option<bool>,
        /// Enable/disable cron scheduler loop (true | false)
        #[arg(long)]
        cron_scheduler: Option<bool>,
        /// Enable/disable Hotwash synthesis (true | false; disabled by default, never blocks startup)
        #[arg(long)]
        hotwash_enabled: Option<bool>,
        /// Harness for Hotwash synthesis (codex | opencode | claude | agy | grok | auto | "")
        #[arg(long)]
        hotwash_harness: Option<String>,
        /// Model for Hotwash synthesis ('auto' picks a model automatically)
        #[arg(long)]
        hotwash_model: Option<String>,
        /// Days of inactivity before unpinned hot memories demote to cold (default: 30)
        #[arg(long)]
        memory_hot_days: Option<u32>,
        /// Days in cold storage without recall before unpinned cold memories roll off (default: 60)
        #[arg(long)]
        memory_cold_days: Option<u32>,
        /// Max retention days for local traces (aggressive roll-off, clamped 1..=7, default: 7)
        #[arg(long)]
        trace_retention_days: Option<u32>,
        /// Hard max cap on stored trace spans (default: 50000)
        #[arg(long)]
        trace_max_spans: Option<usize>,
        /// Enable/disable local loopback OTLP/HTTP trace ingest receiver (default: true)
        #[arg(long)]
        otlp_ingest_enabled: Option<bool>,
        /// Loopback port for local OTLP/HTTP receiver (default: 4318)
        #[arg(long)]
        otlp_ingest_port: Option<u16>,
        /// Enable/disable outbound OTLP trace forwarding (Langfuse / Jaeger / custom)
        #[arg(long)]
        otlp_export_enabled: Option<bool>,
        /// Outbound OTLP preset: none | langfuse | jaeger | custom
        #[arg(long)]
        otlp_export_preset: Option<String>,
        /// Outbound OTLP/HTTP traces URL (e.g. https://cloud.langfuse.com/api/public/otel/v1/traces or http://127.0.0.1:4318/v1/traces)
        #[arg(long)]
        otlp_export_endpoint: Option<String>,
        /// Outbound OTLP headers (comma-separated, e.g. "Authorization=Basic ...")
        #[arg(long)]
        otlp_export_headers: Option<String>,
    },
}

#[derive(Subcommand)]
enum OrchestratorAction {
    /// Inspect Orchestrator Seat status, active harness, installed harnesses, and chat messages
    Status,
    /// List all installed harnesses ready to power the Orchestrator Seat
    Harnesses,
    /// Send a chat message to the live coding-harness Orchestrator Seat
    Chat { message: String },
    /// Switch the Orchestrator Seat harness (codex | opencode | claude | agy | grok | cursor-agent | mock | <profile>)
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
    /// Read screen & scrollback history from a pane target ([m:]w:t:p or seat_id) without scrolling
    Read {
        target: String,
        /// Source: auto | visible | recent | recent-unwrapped | all | transcript
        #[arg(long)]
        source: Option<String>,
        /// Read full pane history (shorthand for --source all)
        #[arg(long)]
        all: bool,
        /// Maximum number of lines to return
        #[arg(long)]
        lines: Option<usize>,
        /// 0-based line offset for pagination from the start of history
        #[arg(long)]
        offset: Option<usize>,
        /// Output format: text | ansi
        #[arg(long)]
        format: Option<String>,
        /// Preserve ANSI escape codes (shorthand for --format ansi)
        #[arg(long)]
        ansi: bool,
        /// Opt-in active wheel harvest on alt-screen panes (default OFF: zero scrolling)
        #[arg(long)]
        harvest_alt_screen: bool,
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
    /// Read screen & scrollback history from an agent pane without scrolling
    Read {
        target: String,
        /// Source: auto | visible | recent | recent-unwrapped | all | transcript
        #[arg(long)]
        source: Option<String>,
        /// Read full pane history (shorthand for --source all)
        #[arg(long)]
        all: bool,
        /// Maximum number of lines to return
        #[arg(long)]
        lines: Option<usize>,
        /// 0-based line offset for pagination from the start of history
        #[arg(long)]
        offset: Option<usize>,
        /// Output format: text | ansi
        #[arg(long)]
        format: Option<String>,
        /// Preserve ANSI escape codes (shorthand for --format ansi)
        #[arg(long)]
        ansi: bool,
        /// Opt-in active wheel harvest on alt-screen panes (default OFF: zero scrolling)
        #[arg(long)]
        harvest_alt_screen: bool,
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
        /// Enable strict TLS 1.3 mTLS for this remote machine
        #[arg(long)]
        mtls: bool,
        /// Optional remote mTLS TCP port (1024-65535, not 22)
        #[arg(long)]
        mtls_port: Option<u16>,
        /// Path to CA certificate PEM to upload for this machine (requires --mtls-cert and --mtls-key)
        #[arg(long)]
        mtls_ca: Option<PathBuf>,
        /// Path to client certificate PEM to upload for this machine (requires --mtls-ca and --mtls-key)
        #[arg(long)]
        mtls_cert: Option<PathBuf>,
        /// Path to client private key PEM to upload for this machine (requires --mtls-ca and --mtls-cert)
        #[arg(long)]
        mtls_key: Option<PathBuf>,
        /// Expected TLS server SAN hostname for peer verification
        #[arg(long)]
        mtls_server_name: Option<String>,
        /// Pinned 64-hex SHA-256 server certificate fingerprint
        #[arg(long)]
        mtls_fingerprint: Option<String>,
        /// Self-hosted DERP endpoint URL, host[:port], /derpmap.json URL, or saved name (strict fail-shut private DERP)
        #[arg(long, alias = "self-hosted", alias = "tailcat-hosted", env = "LATTICE_TAILCAT_DERP")]
        derp: Option<String>,
        /// Optional CA PEM file path for verifying the custom self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_CA")]
        derp_ca: Option<PathBuf>,
        /// Optional pinned 64-hex SHA-256 TLS certificate fingerprint for the custom DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_PIN")]
        derp_pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true)]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long)]
        derp_key_file: Option<PathBuf>,
        /// Per-machine Tailcat DERP mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id for this machine (implies --derp-mode private if unset)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER")]
        derp_server: Option<String>,
    },
    /// Configure TLS 1.3 mTLS settings and certificates for `local` or a remote machine (`tc1`, `ssh1`, ...)
    Mtls {
        /// Machine ID (`local` or remote machine ID like `tc3` / `ssh1`)
        id: String,
        /// Enable TLS 1.3 mTLS for this machine
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Disable TLS 1.3 mTLS for this machine
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
        /// Optional mTLS TCP port (1024-65535, not 22)
        #[arg(long)]
        port: Option<u16>,
        /// Path to CA certificate PEM to upload (requires --cert and --key)
        #[arg(long)]
        ca: Option<PathBuf>,
        /// Path to client/peer certificate PEM to upload (requires --ca and --key)
        #[arg(long)]
        cert: Option<PathBuf>,
        /// Path to client/peer private key PEM to upload (requires --ca and --cert)
        #[arg(long)]
        key: Option<PathBuf>,
        /// Expected TLS server SAN hostname
        #[arg(long)]
        server_name: Option<String>,
        /// Pinned 64-hex SHA-256 server certificate fingerprint
        #[arg(long)]
        fingerprint: Option<String>,
        /// Remove custom peer certificates and revert to host PKI
        #[arg(long)]
        clear_certs: bool,
    },
    /// Run a live TLS 1.3 + hybrid PQC mTLS handshake diagnostic against `local` or a remote machine
    #[command(name = "test-mtls")]
    TestMtls {
        /// Machine ID (`local` or remote machine ID like `tc3` / `ssh1`)
        #[arg(default_value = "local")]
        id: String,
        /// Override target mTLS TCP port
        #[arg(long)]
        port: Option<u16>,
        /// Override CA certificate PEM path (requires --cert and --key)
        #[arg(long)]
        ca: Option<PathBuf>,
        /// Override client certificate PEM path (requires --ca and --key)
        #[arg(long)]
        cert: Option<PathBuf>,
        /// Override client private key PEM path (requires --ca and --cert)
        #[arg(long)]
        key: Option<PathBuf>,
        /// Override expected TLS server SAN hostname
        #[arg(long)]
        server_name: Option<String>,
        /// Override expected 64-hex SHA-256 server certificate fingerprint
        #[arg(long)]
        fingerprint: Option<String>,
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
        /// Address to probe (default: 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },
    /// Run the built-in pure-Rust headless host API in the foreground (used by `lattice host start`)
    #[command(name = "serve-rust", hide = true)]
    ServeRust {
        #[arg(long, default_value_t = 3478)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },
}

#[derive(Subcommand)]
enum TailcatAction {
    /// Show live host Tailcat server status, tc... address, and embedded engine version
    Status,
    /// Start the daemon, host API, and Tailcat; print a tc... address for the Web UI
    #[command(
        alias = "start",
        alias = "up",
        alias = "connect",
        after_help = "\
EXAMPLES:
  lattice tailcat serve                             Default port 3478 (reuses saved key unless --regenerate)
  lattice tailcat serve --seed <secret>             Deterministic tunnel key from <secret> (no random key)
  lattice tailcat serve --key-file <path>           Load pre-provisioned key JSON from explicit path
  lattice tailcat serve --private-key privkey:...   Use explicit WireGuard private key (+ optional --preshared-key)
  lattice tailcat serve --port 4000                 Web UI uses --remote-port 4000 for this computer
  lattice tailcat serve --standalone                Run in foreground (Ctrl-C to stop)
  lattice tailcat serve --regenerate                Rotate key and generate a fresh tc... address"
    )]
    Serve {
        /// Rotate the host Tailcat key and generate a fresh tc... address
        #[arg(long, help_heading = "Tunnel & Port")]
        regenerate: bool,
        /// Local Lattice port(s) to expose (default: --web-port, 3478; rejects port 22 & < 1024)
        #[arg(long, help_heading = "Tunnel & Port")]
        port: Option<String>,
        /// Run the Tailcat server in the foreground instead of handing it to the background host
        #[arg(long, help_heading = "Tunnel & Port")]
        standalone: bool,
        /// Only run the tunnel; do not start the daemon or host API on the exposed port
        #[arg(long, help_heading = "Tunnel & Port")]
        no_host: bool,
        /// Named persistent identity (`~/.config/lattice/tailcat/<name>.json`)
        #[arg(long, default_value = "lattice", help_heading = "Key Provisioning (Optional — Skips Random Generation)")]
        key: String,
        /// Explicit path to a pre-provisioned Tailcat key JSON file
        #[arg(long, env = "LATTICE_TAILCAT_KEY_FILE", help_heading = "Key Provisioning (Optional — Skips Random Generation)")]
        key_file: Option<PathBuf>,
        /// Secret/passphrase to deterministically derive Tailcat private + preshared keys
        #[arg(long, env = "LATTICE_TAILCAT_SEED", help_heading = "Key Provisioning (Optional — Skips Random Generation)")]
        seed: Option<String>,
        /// Explicit Tailcat WireGuard private key (`privkey:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PRIVATE_KEY", help_heading = "Key Provisioning (Optional — Skips Random Generation)")]
        private_key: Option<String>,
        /// Explicit Tailcat WireGuard preshared key (`psk:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PSK", help_heading = "Key Provisioning (Optional — Skips Random Generation)")]
        preshared_key: Option<String>,
        /// Time-boxed pairing window for the first remote UI (default 5m; 0 closes auto-pairing)
        #[arg(long, default_value = "5m", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        pair_window: String,
        /// Allow pairing multiple trusted UIs (default OFF: strict 1-UI pair-once; still enforces single active controller)
        #[arg(long, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        allow_multi_pair: bool,
        /// Maximum concurrent active remote UI controllers (default 1)
        #[arg(long, default_value_t = 1, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        max_remote_controllers: u32,
        /// Legacy compatibility: allow any peer knowing the tc... bearer address (forbidden in work/lockdown profiles)
        #[arg(long, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        allow_unpinned_bearer: bool,
        /// Self-hosted DERP endpoint URL, host[:port], /derpmap.json URL, or saved name (strict fail-shut private DERP)
        #[arg(long, alias = "self-hosted", alias = "tailcat-hosted", env = "LATTICE_TAILCAT_DERP", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp: Option<String>,
        /// Optional CA PEM file path for verifying the custom self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_CA", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_ca: Option<PathBuf>,
        /// Optional pinned 64-hex SHA-256 TLS certificate fingerprint for the custom DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_PIN", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_key_file: Option<PathBuf>,
        /// Force strict DERP relay-only privacy mode (no STUN, no UDP hole-punching, hides peer public IPs)
        #[arg(long, env = "LATTICE_TAILCAT_RELAY_ONLY", hide_env = true, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        relay_only: bool,
        /// DERP relay mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id override
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_server: Option<String>,
        /// Optional public DERP region ID pin (e.g. 1=NYC, 2=SFO, 4=FRA, 8=LDN; skips latency probe)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_REGION", help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        derp_region: Option<i64>,
        /// Ephemeral session TTL (e.g. 2h, 30m); automatically stops serving when elapsed
        #[arg(long, help_heading = "Peer Auth & Relay Policy (ADR-0024)")]
        ttl: Option<String>,
    },
    /// Open a time-boxed pairing window (default 5m) so a Web UI can pair & pin its key
    Pair {
        /// Pairing window duration (default 5m; 0 closes window immediately)
        #[arg(long, default_value = "5m")]
        window: String,
        /// Allow pairing multiple UIs instead of strict 1-UI pair-once
        #[arg(long)]
        allow_multi: bool,
    },
    /// Explicitly allowlist a client Web UI's Tailcat public key (`nodekey:<64-hex>`)
    Allow {
        /// Client Tailcat node public key (`nodekey:<64-hex>` or 64-char hex)
        pubkey: String,
        /// Friendly label for this UI peer
        #[arg(long)]
        label: Option<String>,
        /// Optional pinned SHA-256 fingerprint of this peer's mTLS client certificate
        #[arg(long)]
        cert_fp: Option<String>,
    },
    /// List authorized Tailcat UI peers, active controller lock, and pairing window status
    Peers,
    /// Revoke a paired Tailcat UI peer (by id, pubkey, label, or 'all') and disconnect it live
    Revoke {
        /// Peer ID, label, nodekey:..., or 'all'
        target: String,
    },
    /// Print this machine's persistent Tailcat client public key (`nodekey:...`) for remote allowlisting
    Whoami,
    /// Configure Public / Private / Hybrid / Direct-Only DERP relays and saved private DERP servers
    Derp {
        #[command(subcommand)]
        action: TailcatDerpAction,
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
        /// Self-hosted DERP endpoint URL, host[:port], /derpmap.json URL, or saved name (strict fail-shut private DERP)
        #[arg(long, alias = "self-hosted", alias = "tailcat-hosted", env = "LATTICE_TAILCAT_DERP")]
        derp: Option<String>,
        /// Optional CA PEM file path for verifying the custom self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_CA")]
        derp_ca: Option<PathBuf>,
        /// Optional pinned 64-hex SHA-256 TLS certificate fingerprint for the custom DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_PIN")]
        derp_pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true)]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long)]
        derp_key_file: Option<PathBuf>,
        /// Per-machine Tailcat DERP mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id for this machine (implies --derp-mode private if unset)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER")]
        derp_server: Option<String>,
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
        /// Self-hosted DERP endpoint URL, host[:port], /derpmap.json URL, or saved name (strict fail-shut private DERP)
        #[arg(long, alias = "self-hosted", alias = "tailcat-hosted", env = "LATTICE_TAILCAT_DERP")]
        derp: Option<String>,
        /// Optional CA PEM file path for verifying the custom self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_CA")]
        derp_ca: Option<PathBuf>,
        /// Optional pinned 64-hex SHA-256 TLS certificate fingerprint for the custom DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_PIN")]
        derp_pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true)]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long)]
        derp_key_file: Option<PathBuf>,
        /// Force strict DERP relay-only privacy mode (no STUN, no UDP hole-punching, hides peer public IPs)
        #[arg(long, env = "LATTICE_TAILCAT_RELAY_ONLY", hide_env = true)]
        relay_only: bool,
        /// Tailcat DERP mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id (implies --derp-mode private if unset)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER")]
        derp_server: Option<String>,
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
        /// Self-hosted DERP endpoint URL, host[:port], /derpmap.json URL, or saved name (strict fail-shut private DERP)
        #[arg(long, alias = "self-hosted", alias = "tailcat-hosted", env = "LATTICE_TAILCAT_DERP")]
        derp: Option<String>,
        /// Optional CA PEM file path for verifying the custom self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_CA")]
        derp_ca: Option<PathBuf>,
        /// Optional pinned 64-hex SHA-256 TLS certificate fingerprint for the custom DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_PIN")]
        derp_pin: Option<String>,
        /// Access key for an authenticated self-hosted DERP server
        #[arg(long, env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true)]
        derp_key: Option<String>,
        /// File containing the access key for an authenticated self-hosted DERP server
        #[arg(long)]
        derp_key_file: Option<PathBuf>,
        /// Force strict DERP relay-only privacy mode (no STUN, no UDP hole-punching, hides peer public IPs)
        #[arg(long, env = "LATTICE_TAILCAT_RELAY_ONLY", hide_env = true)]
        relay_only: bool,
        /// Tailcat DERP mode override (public | private | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id (implies --derp-mode private if unset)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER")]
        derp_server: Option<String>,
    },
    /// Parse a Tailcat address locally into public metadata JSON (no network access)
    Parse {
        /// Tailcat address (tc...)
        address: String,
    },
    /// Pre-set or import a deterministic/explicit Tailcat tunnel key (skips random generation)
    #[command(
        alias = "import-key",
        after_help = "\
EXAMPLES:
  lattice tailcat setkey --seed \"my-fleet-secret\"                   Derive & save deterministic keypair
  lattice tailcat setkey --private-key privkey:<64hex>               Import explicit WireGuard private key
  lattice tailcat setkey --private-key <hex> --preshared-key <hex>   Import both private key and PSK
  lattice tailcat setkey --from-file /run/secrets/tailcat.json       Validate & copy existing key JSON"
    )]
    Setkey {
        /// Destination key name under `~/.config/lattice/tailcat/<name>.json` (default: lattice)
        #[arg(long, default_value = "lattice")]
        key: String,
        /// Explicit destination key JSON path (overrides --key)
        #[arg(long, env = "LATTICE_TAILCAT_KEY_FILE")]
        key_file: Option<PathBuf>,
        /// Secret/passphrase to deterministically derive both private + preshared keys
        #[arg(long, env = "LATTICE_TAILCAT_SEED")]
        seed: Option<String>,
        /// Explicit Tailcat WireGuard private key (`privkey:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PRIVATE_KEY")]
        private_key: Option<String>,
        /// Explicit Tailcat WireGuard preshared key (`psk:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PSK")]
        preshared_key: Option<String>,
        /// Import private_key + preshared_key from an existing JSON key file
        #[arg(long)]
        from_file: Option<PathBuf>,
    },
    /// Generate, rotate, or delete a persistent Lattice Tailcat identity key natively
    Genkey {
        /// Key name or path (default: lattice)
        #[arg(long, default_value = "lattice")]
        key: String,
        /// Explicit key JSON path (overrides --key)
        #[arg(long, env = "LATTICE_TAILCAT_KEY_FILE")]
        key_file: Option<PathBuf>,
        /// Derive deterministically from this secret instead of random generation
        #[arg(long, env = "LATTICE_TAILCAT_SEED")]
        seed: Option<String>,
        /// Overwrite an existing key
        #[arg(long)]
        force: bool,
        /// Delete the saved key instead of generating one
        #[arg(long)]
        delete: bool,
    },
}

#[derive(Subcommand)]
enum TailcatDerpAction {
    /// Show active DERP relay mode and all saved private DERP servers
    List,
    /// Set active DERP relay mode: public | private | hybrid | off
    Mode {
        /// Relay mode: public | private | hybrid | off
        mode: String,
    },
    /// Add or update a saved private DERP server (for corporate/self-hosted relays)
    Add {
        /// Unique name/id for this private DERP server (e.g. corp-us)
        name: String,
        /// Direct DERP node hostname (e.g. derp.corp.example)
        #[arg(long)]
        host: Option<String>,
        /// Custom https:// DERP map JSON URL
        #[arg(long)]
        url: Option<String>,
        /// DERP HTTPS port (default 443)
        #[arg(long, default_value_t = 443)]
        derp_port: u16,
        /// STUN UDP port (default 3478)
        #[arg(long, default_value_t = 3478)]
        stun_port: u16,
        /// DERP region ID (default 901)
        #[arg(long, default_value_t = 901)]
        region_id: u32,
        /// Optional pinned IPv4 address for this private DERP node
        #[arg(long)]
        ipv4: Option<String>,
        /// Optional pinned IPv6 address for this private DERP node
        #[arg(long)]
        ipv6: Option<String>,
        /// Optional SHA-256 TLS certificate fingerprint pin (64 hex chars)
        #[arg(long)]
        cert_pin: Option<String>,
        /// Optional private CA PEM path for verifying this DERP server
        #[arg(long)]
        ca: Option<PathBuf>,
        /// Permit corporate RFC1918 private IPs for this server (loopback & cloud IMDS stay unconditionally blocked)
        #[arg(long)]
        allow_private_ip: bool,
        /// Access key sent when authenticating to this private DERP server (never logged or embedded in tc...)
        #[arg(long = "auth-key", alias = "derp-key", env = "LATTICE_TAILCAT_DERP_KEY", hide_env = true)]
        auth_key: Option<String>,
        /// File containing the access key for this private DERP server
        #[arg(long = "auth-key-file", alias = "derp-key-file")]
        auth_key_file: Option<PathBuf>,
        /// HTTP header name for the access key (default: Authorization with `Bearer <key>`)
        #[arg(long)]
        auth_header: Option<String>,
        /// Custom DERP HTTP upgrade path (default: /derp)
        #[arg(long)]
        derp_path: Option<String>,
        /// Optional client certificate PEM path for mTLS authentication to this private DERP server
        #[arg(long)]
        client_cert: Option<PathBuf>,
        /// Optional client private key PEM path for mTLS authentication to this private DERP server
        #[arg(long)]
        client_key: Option<PathBuf>,
    },
    /// Live-test TLS, access key, HTTP 101 upgrade, and DERP🔑 magic for a saved private DERP server
    Test {
        /// Saved server ID or name
        name: String,
    },
    /// Select the active saved private DERP server
    Use {
        /// Saved server ID or name
        name: String,
    },
    /// Remove a saved private DERP server
    Remove {
        /// Saved server ID or name
        name: String,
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
    /// Spawn a headless background Seat Agent (controller worker with auto-shutdown & inbox report)
    Spawn {
        /// Short role name (e.g. reviewer, security, test-writer, backend)
        #[arg(long, default_value = "worker")]
        role: String,
        /// Full task prompt for the background Seat Agent
        #[arg(long)]
        prompt: String,
        /// Optional coding harness (opencode, codex, claude, agy, grok, cursor-agent, mock)
        #[arg(long)]
        harness: Option<String>,
        /// Optional model override
        #[arg(long)]
        model: Option<String>,
        /// Working directory (defaults to caller pane or current dir)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Workspace mode: shared, isolated_worktree, or read_only
        #[arg(long, default_value = "shared")]
        workspace_mode: String,
        /// Timeout in seconds before automatic kill (default 600)
        #[arg(long, default_value_t = 600)]
        timeout_secs: u64,
        /// Block synchronously until the seat completes and print its result
        #[arg(long)]
        wait: bool,
        /// Do not auto-send completion message to parent controller's inbox
        #[arg(long)]
        no_notify: bool,
        /// Optional remote machine name/ID to spawn the seat on
        #[arg(long)]
        machine: Option<String>,
    },
    /// List active (or historical) Seat Agents (controller-spawned and/or bundle run seats)
    List {
        /// Optional bundle or controller run ID (`run_...` / `ctrl_...`); omit to list all active seats
        run_id: Option<String>,
        /// Filter to seats spawned by a specific parent controller seat
        #[arg(long)]
        parent: Option<String>,
        /// Include completed/failed/cancelled seats
        #[arg(long)]
        all: bool,
        /// Optional remote machine name/ID
        #[arg(long)]
        machine: Option<String>,
    },
    /// Check status and result of a Seat Agent
    Status {
        seat_id: String,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Event-driven wait for one or more Seat Agents to finish
    Wait {
        #[arg(required = true)]
        seat_ids: Vec<String>,
        /// Return as soon as the first seat completes instead of waiting for all
        #[arg(long)]
        any: bool,
        #[arg(long, default_value_t = 120000)]
        timeout_ms: u64,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Read a Seat Agent's live output (while running) or final result & transcript (after shutdown)
    Read {
        seat_id: String,
        #[arg(long, default_value_t = 120)]
        lines: usize,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Immediately cancel and shut down a running Seat Agent
    Stop {
        seat_id: String,
        #[arg(long, default_value = "stopped by controller")]
        reason: String,
        #[arg(long)]
        machine: Option<String>,
    },
    /// Show detailed storage record for a single Seat
    Get { seat_id: String },
    /// Show live tool-call activity for a Seat
    Activity { seat_id: String },
    /// Show transcripts for a Seat
    Transcript { seat_id: String },
    /// Run always-on full-text keyword search across persisted Fjall transcripts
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
    /// Load a saved DAG template onto an agent's DAG (accepts exact ID or search query with --best; pass --start to immediately start step 1)
    #[command(alias = "use")]
    Load {
        /// Template ID or search keywords (with --best)
        #[arg(required = true)]
        template: Vec<String>,
        /// Target agent/pane (defaults to self)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
        /// Optional custom title override
        #[arg(long)]
        title: Option<String>,
        /// Merge template nodes onto existing nodes instead of replacing
        #[arg(long)]
        merge: bool,
        /// Auto-load the #1 ranked search match for the given keywords in one command
        #[arg(long, alias = "search")]
        best: bool,
        /// Immediately mark the first ready step as running after loading
        #[arg(long)]
        start: bool,
    },
    /// Search saved DAG templates on this machine (`lattice dag search <keywords> [--limit 10]`)
    #[command(alias = "find")]
    Search {
        /// Keywords to search across template ID, title, tags, description, and steps
        query: Vec<String>,
        /// Max results to return (default: 10)
        #[arg(long, short = 'l', default_value_t = 10)]
        limit: usize,
        /// Pagination offset
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Optional tag/category filter
        #[arg(long)]
        tag: Option<String>,
        /// Optional target pane/machine (accepted uniformly across dag commands)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// List or filter saved DAG templates on this machine (capped at --limit 10 by default for fast context)
    Templates {
        /// Optional search keywords
        query: Vec<String>,
        /// Max results to return (default: 10)
        #[arg(long, short = 'l', default_value_t = 10)]
        limit: usize,
        /// Pagination offset
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Optional tag/category filter
        #[arg(long)]
        tag: Option<String>,
        /// Optional target pane/machine (accepted uniformly across dag commands)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Inspect a saved DAG template's steps, dependencies, prompts, and pass criteria before loading
    #[command(alias = "preview", alias = "show-template")]
    Inspect {
        /// Template ID or unambiguous search query
        template: String,
        /// Optional target pane/machine (accepted uniformly across dag commands)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Import a DAG from a local `.dag.json` file, stdin (`-`), or inline JSON/shorthand onto this pane (machine-scoped)
    Import {
        /// File path, `-` for stdin, or raw JSON/shorthand string
        source: String,
        /// Also save to this machine's DAG library under this template ID
        #[arg(long)]
        save: Option<String>,
        /// Optional title override
        #[arg(long)]
        title: Option<String>,
        /// Optional description when saving to library
        #[arg(long)]
        description: Option<String>,
        /// Optional comma-separated tags when saving to library
        #[arg(long)]
        tags: Option<String>,
        /// Save to library only without replacing the pane's active DAG
        #[arg(long)]
        no_load: bool,
        /// Merge imported nodes onto existing pane DAG nodes
        #[arg(long)]
        merge: bool,
        /// Target agent/pane (defaults to self)
        #[arg(long, short = 't', alias = "for")]
        target: Option<String>,
    },
    /// Save an agent's current DAG as a reusable template on this machine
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
        /// Optional comma-separated tags
        #[arg(long)]
        tags: Option<String>,
    },
    /// Delete a saved DAG template from this machine's library
    #[command(alias = "delete-template")]
    RmTemplate {
        /// Template ID to remove
        template: String,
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
    /// List stored semantic memories (filterable by tier: hot | cold | all)
    List {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        scope_key: Option<String>,
        /// Memory form: episodic | semantic | procedural
        #[arg(long)]
        kind: Option<String>,
        /// Storage tier filter: hot | cold | all
        #[arg(long)]
        tier: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Hybrid search across memories (searches hot first; checks cold only on full hot miss unless --skip-cold)
    Search {
        query: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        scope_key: Option<String>,
        /// Memory form: episodic | semantic | procedural
        #[arg(long)]
        kind: Option<String>,
        /// Force a specific tier: hot | cold | all (omit for automatic hot->cold fallback)
        #[arg(long)]
        tier: Option<String>,
        /// Skip cold fallback even when hot search misses
        #[arg(long)]
        skip_cold: bool,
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
    /// Pin or unpin a memory so it never demotes or expires
    Pin {
        memory_id: String,
        #[arg(long)]
        unpin: bool,
    },
    /// Delete a memory by ID
    Delete { memory_id: String },
    /// Prune expired memories and run hot->cold demotion + cold roll-off + WAL compaction
    Prune,
    /// Run hot->cold demotion (30d unused), cold roll-off (60d cold), and incremental compaction
    Maintain {
        /// Override hot->cold inactivity threshold in days
        #[arg(long)]
        hot_days: Option<u32>,
        /// Override cold roll-off inactivity threshold in days
        #[arg(long)]
        cold_days: Option<u32>,
    },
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
    /// List local OTel trace spans (filterable by harness, pane/seat, trace ID, kind, status, query)
    List {
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        bundle: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long)]
        trace_id: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 200)]
        limit: usize,
    },
    /// Show trace store stats, 7-day roll-off policy, OTLP receiver/forwarder, and connected harnesses
    Status,
    /// Ingest a trace event from a coding harness hook (reads JSON payload from stdin)
    Ingest {
        #[arg(long, default_value = "harness")]
        harness: String,
        #[arg(long)]
        event: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        /// Optional inline JSON payload (when omitted, reads from stdin)
        #[arg(long)]
        payload: Option<String>,
    },
    /// Auto-detect installed coding harnesses and enable native tracing hooks/plugins (skips uninstalled cleanly)
    Enable {
        /// Auto-detect all installed harnesses on this machine and configure only those
        #[arg(long)]
        auto: bool,
        /// Specific harness(es) to enable (repeatable or comma-separated: claude,codex,opencode,agy,grok,cursor-agent)
        #[arg(long = "harness", value_delimiter = ',')]
        harnesses: Vec<String>,
        /// Pre-configure hooks even if a requested harness is not currently installed (or re-write existing hooks)
        #[arg(long)]
        force: bool,
    },
    /// Disable Lattice tracing hooks/plugins for selected harness(es) or all harnesses
    Disable {
        /// Specific harness(es) to disable (repeatable or comma-separated)
        #[arg(long = "harness", value_delimiter = ',')]
        harnesses: Vec<String>,
        /// Disable tracing across all supported coding harnesses
        #[arg(long)]
        all: bool,
    },
    /// Install native Lattice trace hooks/plugins into coding harnesses (all | claude | codex | opencode | agy | grok | cursor-agent)
    Install {
        #[arg(default_value = "all")]
        target: String,
    },
    /// Remove Lattice trace hooks/plugins from coding harnesses (all | claude | codex | opencode | agy | grok | cursor-agent)
    Uninstall {
        #[arg(default_value = "all")]
        target: String,
    },
    /// Aggressively roll off traces older than retention_days (max 7d) or over max_spans and compact storage
    Prune {
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        max_spans: Option<usize>,
        /// Purge ALL stored traces (resets trace count to 0 and compacts storage)
        #[arg(long)]
        all: bool,
    },
    /// Configure opt-in OTLP/HTTP trace forwarding (Langfuse, Jaeger, or custom OTLP endpoint)
    Forward {
        /// Preset: langfuse | jaeger | custom | none
        #[arg(long)]
        preset: Option<String>,
        /// Destination OTLP/HTTP traces URL
        #[arg(long)]
        endpoint: Option<String>,
        /// Extra headers (repeatable, e.g. --header "Authorization=Basic ...")
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Enable forwarding
        #[arg(long)]
        enable: bool,
        /// Disable forwarding
        #[arg(long)]
        disable: bool,
    },
}

#[derive(Subcommand)]
enum EvalAction {
    /// Run local SEC-03 guardrail evaluation on a registered Bundle ID
    Run {
        bundle_id: String,
        #[arg(long)]
        candidate: Option<PathBuf>,
        #[arg(long)]
        auto_apply: bool,
    },
    /// Configure and inspect the LLM-as-Judge decision model & fallback status
    Judge {
        #[command(subcommand)]
        action: EvalJudgeAction,
    },
    /// Create, import (from traces or JSONL), list, and inspect persistent evaluation datasets
    Dataset {
        #[command(subcommand)]
        action: EvalDatasetAction,
    },
    /// Run looping LLM-as-Judge evaluations across stored datasets or traces and inspect DB results
    Loop {
        #[command(subcommand)]
        action: EvalLoopAction,
    },
    /// Manage live online trace eval targets (auto-evaluate active traces & flag violations)
    Target {
        #[command(subcommand)]
        action: EvalTargetAction,
    },
    /// Inspect, resolve, and export stored flagged traces & dataset eval failures
    Flag {
        #[command(subcommand)]
        action: EvalFlagAction,
    },
    /// Manage ScoreConfigs (NUMERIC, CATEGORICAL, BOOLEAN, TEXT schemas)
    ScoreConfig {
        #[command(subcommand)]
        action: EvalScoreConfigAction,
    },
    /// Upsert, list, delete, and aggregate first-class Scores across traces, spans, and runs
    Score {
        #[command(subcommand)]
        action: EvalScoreAction,
    },
    /// Create and list reusable versioned EvalTemplates (llm_judge, deterministic, trajectory, budget, sandbox)
    Template {
        #[command(subcommand)]
        action: EvalTemplateAction,
    },
    /// Manage online/offline JobConfigurations and inspect JobExecutions
    Job {
        #[command(subcommand)]
        action: EvalJobAction,
    },
    /// Manage human review Annotation Queues & promote reviewed items into regression datasets
    Queue {
        #[command(subcommand)]
        action: EvalQueueAction,
    },
}

#[derive(Subcommand)]
enum EvalScoreConfigAction {
    /// Create a ScoreConfig schema (NUMERIC, CATEGORICAL, BOOLEAN, or TEXT)
    Create {
        name: String,
        #[arg(long, default_value = "NUMERIC")]
        data_type: String,
        #[arg(long)]
        min: Option<f64>,
        #[arg(long)]
        max: Option<f64>,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List ScoreConfigs
    List {
        #[arg(long)]
        include_archived: bool,
    },
    /// Archive or unarchive a ScoreConfig
    Archive {
        config_id: String,
        #[arg(long)]
        unarchive: bool,
    },
}

#[derive(Subcommand)]
enum EvalScoreAction {
    /// Upsert a Score linked to a trace, span, session, or dataset run
    Upsert {
        name: String,
        #[arg(long)]
        trace_id: Option<String>,
        #[arg(long)]
        span_id: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        item_id: Option<String>,
        #[arg(long)]
        value: Option<f64>,
        #[arg(long)]
        string_value: Option<String>,
        #[arg(long, default_value = "NUMERIC")]
        data_type: String,
        #[arg(long, default_value = "API")]
        source: String,
        #[arg(long)]
        config_id: Option<String>,
        #[arg(long)]
        comment: Option<String>,
    },
    /// List Scores with optional parent/source filters
    List {
        #[arg(long)]
        trace_id: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        machine_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Delete a Score by ID
    Delete { score_id: String },
    /// Compute aggregate stats (mean, min, max, p50, p95, stddev) across Scores
    Stats {
        #[arg(long)]
        trace_id: Option<String>,
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum EvalTemplateAction {
    /// Create a new versioned EvalTemplate
    Create {
        name: String,
        #[arg(long, default_value = "llm_judge")]
        kind: String,
        #[arg(long, default_value = "")]
        prompt: String,
        #[arg(long)]
        score_config_id: Option<String>,
    },
    /// List versioned EvalTemplates
    List {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Inspect an EvalTemplate by ID
    Get { template_id: String },
}

#[derive(Subcommand)]
enum EvalJobAction {
    /// Create or update an online/offline EvalJobConfig
    Create {
        name: String,
        #[arg(long = "check", default_value = "")]
        check_message: String,
        #[arg(long)]
        template_id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long, default_value_t = 1.0)]
        sampling: f64,
        #[arg(long, default_value_t = 0)]
        delay_ms: u64,
        #[arg(long)]
        queue_id_on_flag: Option<String>,
        #[arg(long)]
        inactive: bool,
    },
    /// List EvalJobConfigs
    List {
        #[arg(long)]
        active_only: bool,
    },
    /// Delete an EvalJobConfig
    Delete { job_id: String },
    /// List EvalJobExecution audit logs
    Executions {
        #[arg(long)]
        job_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum EvalQueueAction {
    /// Create a human review Annotation Queue
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List Annotation Queues
    List,
    /// Enqueue a trace/flag into an Annotation Queue
    Enqueue {
        queue_id: String,
        object_id: String,
        #[arg(long, default_value = "trace")]
        object_type: String,
    },
    /// List items inside an Annotation Queue
    Items {
        queue_id: String,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Complete a review item and optionally promote it to a regression dataset
    Complete {
        queue_id: String,
        queue_item_id: String,
        #[arg(long)]
        promote_to_dataset: Option<String>,
    },
}

#[derive(Subcommand)]
enum EvalTargetAction {
    /// Create or update a live trace eval target (requires --check criteria)
    Create {
        name: String,
        /// Required pass/fail check criteria describing what the decision model checks
        #[arg(long = "check", alias = "rubric")]
        check_message: String,
        #[arg(long)]
        target_id: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        threshold: Option<f64>,
        #[arg(long)]
        sampling_rate: Option<f64>,
        /// When to flag: fail | below_threshold | pass
        #[arg(long)]
        flag_on: Option<String>,
        #[arg(long)]
        judge_harness: Option<String>,
        #[arg(long)]
        judge_model: Option<String>,
        /// Create disabled initially (default: enabled)
        #[arg(long)]
        disabled: bool,
    },
    /// List live trace eval targets
    List {
        #[arg(long)]
        enabled_only: bool,
    },
    /// Show details and live stats for an eval target
    Get { target_id: String },
    /// Turn ON live trace evaluation for a target
    Enable { target_id: String },
    /// Turn OFF live trace evaluation for a target
    Disable { target_id: String },
    /// Delete a live trace eval target
    Delete { target_id: String },
}

#[derive(Subcommand)]
enum EvalFlagAction {
    /// List stored flagged traces and dataset failures
    List {
        /// Filter by source: live_trace | dataset_run
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        target_id: Option<String>,
        #[arg(long)]
        eval_run_id: Option<String>,
        /// Show only unacknowledged flags
        #[arg(long)]
        unacknowledged: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect full stored flagged trace/dataset payload by flag ID
    Get { flag_id: String },
    /// Mark a stored flag as acknowledged/resolved with an optional note
    Resolve {
        flag_id: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        reopen: bool,
    },
    /// Delete a stored eval flag
    Delete { flag_id: String },
    /// Export flagged traces/items into a regression EvalDataset (preserving each item's check)
    ToDataset {
        #[arg(long = "flag")]
        flag_ids: Vec<String>,
        #[arg(long)]
        target_id: Option<String>,
        #[arg(long)]
        eval_run_id: Option<String>,
        #[arg(long)]
        dataset_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum EvalJudgeAction {
    /// Show configured LLM-as-Judge model, live availability, and active fallback alert
    Status,
    /// List live authenticated harnesses and their up-to-date provider decision models
    Models,
    /// Configure the LLM-as-Judge harness, model, decision mode, and pass threshold
    Set {
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        threshold: Option<f64>,
    },
    /// Calibrate LLM-as-Judge EVAL scores against human ANNOTATION scores (Cohen's kappa, F1, precision, recall)
    Calibrate {
        #[arg(long)]
        score_name: Option<String>,
        #[arg(long, default_value_t = 0.5)]
        threshold: f64,
    },
}

#[derive(Subcommand)]
enum EvalDatasetAction {
    /// Create an empty named dataset in the local Fjall database
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// List all stored evaluation datasets
    List,
    /// Show dataset metadata by ID
    Get { dataset_id: String },
    /// List items inside a stored dataset (optionally pinned to a historical version)
    Items {
        dataset_id: String,
        #[arg(long)]
        version: Option<u64>,
        #[arg(long)]
        include_archived: bool,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Add a single item (with optional per-item --check) directly to a stored dataset
    AddItem {
        dataset_id: String,
        #[arg(long)]
        input: String,
        #[arg(long)]
        check: Option<String>,
        #[arg(long)]
        expected: Option<String>,
        #[arg(long)]
        actual: Option<String>,
    },
    /// Update an existing dataset item (appends a new immutable version snapshot)
    ItemUpdate {
        dataset_id: String,
        item_id: String,
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        check: Option<String>,
        #[arg(long)]
        expected: Option<String>,
        #[arg(long)]
        actual: Option<String>,
    },
    /// Archive or unarchive a dataset item
    ItemArchive {
        dataset_id: String,
        item_id: String,
        #[arg(long)]
        unarchive: bool,
    },
    /// Delete a dataset item
    ItemDelete { dataset_id: String, item_id: String },
    /// Snapshot live captured traces across local + connected peers into a stored evaluation dataset
    FromTraces {
        #[arg(long)]
        dataset_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long = "target-machine")]
        machines: Vec<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Import a JSONL or JSON array dataset file into the local Fjall database (chunked for large files)
    Import {
        path: PathBuf,
        #[arg(long)]
        dataset_id: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Delete a stored dataset and all its items
    Delete { dataset_id: String },
}

#[derive(Subcommand)]
enum EvalLoopAction {
    /// Start a looping LLM-as-Judge evaluation over a stored dataset (or inline --from-traces)
    Start {
        #[arg(long)]
        dataset: Option<String>,
        #[arg(long)]
        dataset_version: Option<u64>,
        /// `"retroactive"` (judge captured outputs) | `"experiment"` (replay input against subject harness/model)
        #[arg(long)]
        run_mode: Option<String>,
        #[arg(long)]
        from_traces: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long)]
        query: Option<String>,
        /// Pass/fail check message (required unless every dataset item defines its own per-item 'check')
        #[arg(long = "check", alias = "rubric")]
        rubric: Option<String>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        threshold: Option<f64>,
        #[arg(long)]
        judge_harness: Option<String>,
        #[arg(long)]
        judge_model: Option<String>,
        #[arg(long)]
        subject_harness: Option<String>,
        #[arg(long)]
        subject_model: Option<String>,
        #[arg(long)]
        max_cost: Option<f64>,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        #[arg(long)]
        max_items: Option<usize>,
        /// Wait until the background eval loop completes and print final summary
        #[arg(long)]
        wait: bool,
    },
    /// List persisted eval loop runs
    List {
        #[arg(long)]
        dataset: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Get live progress and aggregate metrics for an eval loop run
    Get { eval_run_id: String },
    /// List stored per-item judge results for an eval loop run
    Results {
        eval_run_id: String,
        #[arg(long)]
        decision: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Cancel a running eval loop
    Cancel { eval_run_id: String },
    /// Crash-resume an interrupted/cancelled eval loop skipping already-completed items
    Resume {
        eval_run_id: String,
        #[arg(long)]
        concurrency: Option<usize>,
    },
    /// Compare baseline vs candidate eval runs (item-by-item regressions, improvements, pass@k & deltas)
    Compare {
        baseline_run_id: String,
        candidate_run_id: String,
    },
}

#[derive(Subcommand)]
enum QueueAction {
    /// Create or update a named durable queue in embedded Fjall storage
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        max_attempts: Option<u32>,
        #[arg(long)]
        visibility_timeout_ms: Option<u64>,
        #[arg(long)]
        backoff_base_ms: Option<u64>,
        #[arg(long)]
        backoff_max_ms: Option<u64>,
        /// Maximum active (ready + delayed + leased) job depth before rejecting pushes
        #[arg(long)]
        max_depth: Option<usize>,
        /// Default per-job TTL in milliseconds before expiration
        #[arg(long)]
        ttl_ms: Option<u64>,
        /// Retention duration in milliseconds for completed jobs before pruning
        #[arg(long)]
        completed_retention_ms: Option<u64>,
        /// Idempotency deduplication key TTL in milliseconds
        #[arg(long)]
        idempotency_ttl_ms: Option<u64>,
        /// Optional Dead-Letter Queue name to route dead jobs into
        #[arg(long)]
        dlq: Option<String>,
        /// Optional alert target (seat/queue) notified when a job enters DLQ
        #[arg(long)]
        dlq_alert: Option<String>,
        /// Queue namespace (e.g. host, agent:<slug>, run:<id>)
        #[arg(long)]
        namespace: Option<String>,
        /// Restrict queue access to host-control callers only (deny agent/adapter seats)
        #[arg(long)]
        control_only: bool,
    },
    /// List queues and live counts on this machine (or --machine <peer>)
    List,
    /// Multi-machine parallel overview of queues across local + all connected Tailcat/SSH peers
    Overview {
        #[arg(long = "target-machine")]
        machines: Vec<String>,
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },
    /// Show config and live ready/delayed/leased/completed/dead counts for a queue
    Stats { name: String },
    /// Pause job leasing for a queue (or a single --lane)
    Pause {
        name: String,
        /// Pause only a specific lane without pausing the whole queue
        #[arg(long)]
        lane: Option<String>,
    },
    /// Resume job leasing for a paused queue (or a single --lane)
    Resume {
        name: String,
        /// Resume only a specific lane
        #[arg(long)]
        lane: Option<String>,
    },
    /// Purge jobs in a queue (optionally filtered by --status)
    Purge {
        name: String,
        #[arg(long)]
        status: Option<String>,
    },
    /// Delete a queue and all its jobs
    Delete { name: String },
    /// Push a new job onto a queue (auto-creates queue; supports lanes, priority, delay, and idempotency key)
    Push {
        queue: String,
        /// Optional positional JSON payload string (alternative to --payload / --payload-file / stdin)
        payload_pos: Option<String>,
        /// Logical lane within the queue (default: "default"; [a-zA-Z0-9._:-]{1,48})
        #[arg(long, default_value = "default")]
        lane: String,
        /// Logical job type (e.g. ticket.triage, webhook.ingest)
        #[arg(long = "type", default_value = "default")]
        job_type: String,
        /// JSON payload string (reads stdin if omitted and stdin is piped)
        #[arg(long)]
        payload: Option<String>,
        /// Load JSON payload from file
        #[arg(long)]
        payload_file: Option<PathBuf>,
        /// Priority -100..=100 (higher priority pulled first)
        #[arg(long)]
        priority: Option<i32>,
        /// Delay visibility by N milliseconds
        #[arg(long)]
        delay_ms: Option<u64>,
        /// Override max attempts before moving to DLQ
        #[arg(long)]
        max_attempts: Option<u32>,
        /// Idempotency/deduplication key (re-pushing returns existing job without duplicating)
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Per-job TTL in milliseconds before automatic expiration
        #[arg(long)]
        ttl_ms: Option<u64>,
        /// Forward push to a remote peer machine (spools locally if peer is offline)
        #[arg(long)]
        target_machine: Option<String>,
    },
    /// Pull and lease ready job(s) from a queue (supports multi-lane filtering/strategies & --wait-ms long-polling)
    Pull {
        queue: String,
        /// Filter/order pull to specific lane(s) (repeatable or comma-separated, e.g. --lane urgent --lane default)
        #[arg(long = "lane", value_delimiter = ',')]
        lanes: Vec<String>,
        /// Multi-lane pull strategy: priority | round_robin | strict
        #[arg(long, default_value = "priority")]
        strategy: String,
        #[arg(long, default_value_t = 1)]
        limit: usize,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long)]
        lease_ms: Option<u64>,
        /// Long-poll up to N ms (max 30000) waiting for a ready job
        #[arg(long, default_value_t = 0)]
        wait_ms: u64,
    },
    /// Extend lease visibility timeout for an in-flight job
    Heartbeat {
        job_id: String,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long)]
        extend_ms: Option<u64>,
    },
    /// Acknowledge successful completion of a job with optional JSON result
    Ack {
        job_id: String,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long)]
        result: Option<String>,
    },
    /// Reject/fail a job with exponential backoff retry (moves to DLQ after max_attempts or --dead)
    Nack {
        job_id: String,
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long)]
        error: Option<String>,
        #[arg(long)]
        retry_delay_ms: Option<u64>,
        /// Skip remaining retries and move immediately to Dead-Letter Queue
        #[arg(long)]
        dead: bool,
    },
    /// List jobs in a queue (optionally filtered by ready|delayed|leased|completed|dead and --lane)
    Jobs {
        queue: String,
        #[arg(long)]
        status: Option<String>,
        /// Filter jobs to a specific lane
        #[arg(long)]
        lane: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect a single job by ID
    Job {
        job_id: String,
        #[arg(long)]
        queue: Option<String>,
    },
    /// Inspect or replay Dead-Letter Queue (DLQ) jobs
    Dlq {
        #[command(subcommand)]
        action: QueueDlqAction,
    },
    /// Run a native worker loop pulling jobs with automatic lease heartbeating (`--exec` OR zero-script `--to-agent`/`--to-adapter`/`--to-queue`)
    Work {
        /// Primary queue name(s) (comma-separated supported; optional if --queue is provided)
        #[arg(value_delimiter = ',')]
        queue: Vec<String>,
        /// Additional/repeatable queue name(s) (comma-separated supported)
        #[arg(long = "queue", value_delimiter = ',')]
        extra_queues: Vec<String>,
        /// Filter/order pull to specific lane(s) (repeatable or comma-separated)
        #[arg(long = "lane", value_delimiter = ',')]
        lanes: Vec<String>,
        /// Multi-lane pull strategy: priority | round_robin | strict
        #[arg(long, default_value = "priority")]
        strategy: String,
        /// Shell command to execute per job (receives job JSON on stdin + LATTICE_JOB_ID/LATTICE_QUEUE/LATTICE_JOB_LANE/LATTICE_JOB_TYPE env vars)
        #[arg(long = "exec")]
        exec_cmd: Option<String>,
        /// Zero-script native target: deliver each job as a queued agent message to `<seat>`
        #[arg(long)]
        to_agent: Option<String>,
        /// Zero-script native target: invoke outbound API adapter `<name>` with each job's payload
        #[arg(long)]
        to_adapter: Option<String>,
        /// Zero-script native target: forward each job's payload to `<target_queue>` (supports `peer:queue`)
        #[arg(long)]
        to_queue: Option<String>,
        /// Optional `{{field}}` prompt template rendered from job payload for `--to-agent`
        #[arg(long)]
        prompt_template: Option<String>,
        /// Pull/ack/nack jobs from a remote peer machine instead of local daemon
        #[arg(long)]
        from_machine: Option<String>,
        /// Max concurrent jobs processed in parallel (1..=32)
        #[arg(long, default_value_t = 1)]
        concurrency: usize,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long, default_value_t = 30_000)]
        lease_ms: u64,
        #[arg(long, default_value_t = 5_000)]
        wait_ms: u64,
        /// Process at most one batch/job and exit
        #[arg(long)]
        once: bool,
    },
}

#[derive(Subcommand)]
enum QueueDlqAction {
    /// List dead-letter jobs in a queue
    List {
        queue: String,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Replay dead-letter job(s) back to ready pending state (resets attempts to 0)
    Replay {
        queue: String,
        #[arg(long)]
        job_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// Encrypt and store a secret or TLS PEM cert/key in the write-only vault (reads stdin if no --value/--file/--env)
    Set {
        name: String,
        /// Secret kind: token | api_key | basic | header | ca_cert | client_cert | client_key | generic
        #[arg(long, default_value = "token")]
        kind: String,
        /// Secret value directly (prefer --file, --env, or piped stdin to keep secrets out of shell history)
        #[arg(long)]
        value: Option<String>,
        /// Load secret or PEM certificate/key bytes from file
        #[arg(long)]
        file: Option<PathBuf>,
        /// Read secret value from an environment variable name
        #[arg(long = "env")]
        env_var: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List write-only vault secret metadata (never returns secret values)
    List,
    /// Show metadata and non-reversible rotation fingerprint for one secret (never returns value)
    Meta { name: String },
    /// Delete a stored secret from the vault
    Delete { name: String },
    /// Multi-machine parallel metadata overview across local + connected peers (never returns values)
    Overview {
        #[arg(long = "target-machine")]
        machines: Vec<String>,
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },
}

#[derive(Subcommand)]
enum ApiAdapterAction {
    /// Define or update an outbound REST / GraphQL / Protobuf API adapter bound to Vault secrets & a target Queue
    Create {
        name: String,
        /// Outbound URL (supports http://, https://, and {{var}} template placeholders)
        #[arg(long)]
        url: String,
        /// Protocol: rest | graphql | protobuf
        #[arg(long, default_value = "rest")]
        protocol: String,
        /// HTTP method: GET | POST | PUT | PATCH | DELETE
        #[arg(long)]
        method: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
        /// Auth kind: none | bearer | api_key | basic | header
        #[arg(long, default_value = "none")]
        auth_kind: String,
        /// Write-only Vault secret name for auth token/key/password
        #[arg(long)]
        auth_secret: Option<String>,
        /// Header name for api_key or header auth (default X-API-Key)
        #[arg(long)]
        auth_header: Option<String>,
        /// Optional header prefix (e.g. "Bearer ")
        #[arg(long)]
        auth_prefix: Option<String>,
        /// Username for basic auth (password read from --auth-secret in Vault)
        #[arg(long)]
        auth_user: Option<String>,
        /// Static non-secret header (`Name=Value`, repeatable)
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Vault-backed secret header (`Header-Name=vault_secret_name`, repeatable)
        #[arg(long = "secret-header")]
        secret_headers: Vec<String>,
        /// Vault secret name (`kind=ca_cert`) for custom TLS root CA PEM
        #[arg(long)]
        ca_cert: Option<String>,
        /// Vault secret name (`kind=client_cert`) for mTLS client certificate PEM
        #[arg(long)]
        client_cert: Option<String>,
        /// Vault secret name (`kind=client_key`) for mTLS client private key PEM
        #[arg(long)]
        client_key: Option<String>,
        #[arg(long)]
        content_type: Option<String>,
        /// GraphQL query string (or `@path/to/query.graphql`)
        #[arg(long)]
        graphql_query: Option<String>,
        #[arg(long)]
        graphql_operation: Option<String>,
        /// Draft 2020-12 JSON Schema validating returned response structure (JSON string or `@path/to/schema.json`)
        #[arg(long)]
        response_schema: Option<String>,
        /// Dot-path to extract from response JSON before validating/queuing (e.g. `data.tickets`)
        #[arg(long)]
        extract_path: Option<String>,
        /// When extracted response is a JSON array, enqueue each item as a separate job
        #[arg(long)]
        split_array: bool,
        /// Target built-in `lattice queue` name to enqueue validated response(s) into
        #[arg(long)]
        queue: Option<String>,
        /// Override queue job_type (default `adapter.<name>`)
        #[arg(long)]
        job_type: Option<String>,
        /// Dot-path inside each queued item (e.g. `id`) used as queue idempotency_key
        #[arg(long)]
        idempotency_field: Option<String>,
        #[arg(long)]
        priority: Option<i32>,
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
        /// Protobuf field tag mapping (`tag=name`, repeatable, e.g. `--proto-field 1=id --proto-field 2=title`)
        #[arg(long = "proto-field")]
        proto_fields: Vec<String>,
        /// JSON pagination configuration (mode, next_cursor_path, cursor_param, max_pages, ...)
        #[arg(long)]
        pagination_json: Option<String>,
        /// JSON retry/backoff policy (max_retries, base_delay_ms, max_delay_ms, retry_on_status)
        #[arg(long)]
        retry_json: Option<String>,
        /// JSON redirect policy (follow_redirects, max_redirects, same_origin_only)
        #[arg(long)]
        redirect_json: Option<String>,
        /// Declarative JSON filter expression applied to extracted items
        #[arg(long)]
        filter_json: Option<String>,
        /// Declarative JSON transform specification applied to extracted items
        #[arg(long)]
        transform_json: Option<String>,
        /// Declarative JSON array of route rules for multi-destination routing
        #[arg(long)]
        routes_json: Option<String>,
        /// Route evaluation mode: first | all
        #[arg(long)]
        route_match_mode: Option<String>,
        /// Allow/deny agent/adapter seats from invoking this adapter (`--allow-adapter-invoke` or `--allow-adapter-invoke=false`)
        #[arg(long, num_args = 0..=1, default_missing_value = "true")]
        allow_adapter_invoke: Option<bool>,
        /// Target machine slug for remote execution/enqueue routing
        #[arg(long)]
        target_machine: Option<String>,
        /// Explicitly allow sending Vault secrets over plaintext http:// to non-loopback hosts (default: false)
        #[arg(long)]
        allow_insecure_http: bool,
    },
    /// List configured API adapters
    List,
    /// Inspect an API adapter definition (shows Vault secret names only, never values)
    Get { name: String },
    /// Delete an API adapter definition
    Delete { name: String },
    /// Multi-machine parallel overview of API adapters across local + connected peers
    Overview {
        #[arg(long = "target-machine")]
        machines: Vec<String>,
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },
    /// Invoke a configured API adapter (injects Vault secrets/certs in daemon RAM, validates schema, enqueues to Queue)
    Call {
        name: String,
        /// Template variable `key=value` for `{{key}}` URL/header placeholders (repeatable)
        #[arg(long = "var")]
        vars: Vec<String>,
        /// Request JSON body (or GraphQL variables / Protobuf field spec JSON)
        #[arg(long)]
        body: Option<String>,
        /// Load request JSON body from file
        #[arg(long)]
        body_file: Option<PathBuf>,
        /// Raw base64 request bytes (e.g. raw Protobuf wire bytes)
        #[arg(long)]
        body_b64: Option<String>,
        /// Override destination queue for this call
        #[arg(long)]
        queue: Option<String>,
        /// Return validated response without pushing to target_queue
        #[arg(long)]
        no_enqueue: bool,
        /// Resume from & advance persistent adapter pagination/poll cursor
        #[arg(long)]
        use_cursor: bool,
        /// Cursor scope key (defaults to "default")
        #[arg(long)]
        cursor_scope: Option<String>,
    },
    /// Inspect or reset persistent adapter poll/pagination cursors
    Cursor {
        #[command(subcommand)]
        action: ApiAdapterCursorAction,
    },
}

#[derive(Subcommand)]
enum ApiAdapterCursorAction {
    /// Get current persistent cursor state for an API adapter
    Get {
        name: String,
        #[arg(long, default_value = "default")]
        scope: String,
    },
    /// Reset persistent cursor state for an API adapter
    Reset {
        name: String,
        #[arg(long, default_value = "default")]
        scope: String,
    },
}

#[derive(Subcommand)]
enum LoopAction {
    /// Create or update a native background automation loop
    #[command(alias = "upsert")]
    Create {
        name: String,
        /// Loop kind: queue_consumer | adapter_poll | file_watch | agent_watch
        #[arg(long, default_value = "queue_consumer")]
        kind: String,
        /// Source queue name (for queue_consumer)
        #[arg(long)]
        queue: Option<String>,
        /// Filter/order queue_consumer pulls to specific lane(s) (repeatable or comma-separated)
        #[arg(long = "lane", value_delimiter = ',')]
        lanes: Vec<String>,
        /// Multi-lane pull strategy for queue_consumer: priority | round_robin | strict
        #[arg(long)]
        lane_strategy: Option<String>,
        /// Remote peer machine hosting the source queue (for federated queue_consumer)
        #[arg(long)]
        source_machine: Option<String>,
        /// Source API adapter name (for adapter_poll)
        #[arg(long)]
        adapter: Option<String>,
        /// Filesystem path to watch (for file_watch, repeatable)
        #[arg(long = "watch-path")]
        watch_paths: Vec<String>,
        /// Filename glob/regex pattern to match (for file_watch, repeatable)
        #[arg(long = "pattern")]
        patterns: Vec<String>,
        /// Target agent seat/pane to watch (for agent_watch)
        #[arg(long)]
        target_seat: Option<String>,
        /// Remote target machine (for agent_watch)
        #[arg(long)]
        target_machine: Option<String>,
        /// Poll/tick interval in milliseconds
        #[arg(long)]
        interval_ms: Option<u64>,
        /// Cron expression schedule (5-field standard cron)
        #[arg(long)]
        cron: Option<String>,
        /// Idle quiet period in milliseconds before firing agent_watch/agent actions
        #[arg(long)]
        idle_grace_ms: Option<u64>,
        /// Maximum number of loop ticks/iterations before auto-stopping
        #[arg(long)]
        max_ticks: Option<u64>,
        /// Max concurrent action executions (1..=32)
        #[arg(long)]
        concurrency: Option<u32>,
        /// Rate limit (max executions per minute)
        #[arg(long)]
        rate_limit_per_min: Option<u32>,
        /// Queue job lease duration in milliseconds (for queue_consumer)
        #[arg(long)]
        lease_ms: Option<u64>,
        /// Emit initial events for existing files on file_watch startup
        #[arg(long)]
        emit_initial: bool,
        /// Declarative JSON filter AST applied to source events
        #[arg(long)]
        filter_json: Option<String>,
        /// Declarative JSON transform AST applied to source events
        #[arg(long)]
        transform_json: Option<String>,
        /// Declarative JSON array of route rules for route action
        #[arg(long)]
        routes_json: Option<String>,
        /// Route match mode: first | all
        #[arg(long)]
        route_match_mode: Option<String>,
        /// Action kind: agent | adapter | enqueue | route | send_agent_msg | start_bundle
        #[arg(long)]
        action_kind: Option<String>,
        /// Action target agent seat ID/name
        #[arg(long)]
        action_seat: Option<String>,
        /// Action headless coding harness (e.g. codex, opencode, claude, mock)
        #[arg(long)]
        action_harness: Option<String>,
        /// Action model ID override for headless agent execution
        #[arg(long)]
        action_model: Option<String>,
        /// Action prompt/message template (`{{field}}` interpolation)
        #[arg(long)]
        action_prompt: Option<String>,
        /// Action outbound API adapter name
        #[arg(long)]
        action_adapter: Option<String>,
        /// Action destination queue name (supports `peer:queue`)
        #[arg(long)]
        action_queue: Option<String>,
        /// Action remote peer machine slug
        #[arg(long)]
        action_machine: Option<String>,
        /// Action Agent Bundle ID to start
        #[arg(long)]
        action_bundle: Option<String>,
        /// Optional output queue for capturing agent/adapter results
        #[arg(long)]
        output_queue: Option<String>,
        /// Escape hatch: arbitrary full JSON object for action configuration
        #[arg(long)]
        action_json: Option<String>,
        /// Create loop in disabled state
        #[arg(long)]
        disabled: bool,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List configured automation loops (use --all-machines for multi-machine overview)
    List {
        #[arg(long)]
        enabled_only: bool,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        all_machines: bool,
    },
    /// Show detailed configuration and runtime counters for one loop
    Get { name: String },
    /// Pause a running automation loop
    Pause { name: String },
    /// Resume a paused automation loop
    Resume { name: String },
    /// Delete an automation loop
    Delete { name: String },
    /// Trigger one immediate execution tick of a loop (`loop.run_now`)
    Run {
        name: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// View recent execution logs for a loop
    Logs {
        name: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show overall loop supervisor status
    Status,
}

#[derive(Subcommand)]
enum WebhookAction {
    /// Create or update an inbound HTTP webhook endpoint
    #[command(alias = "upsert")]
    Create {
        slug: String,
        /// Target queue name (supports `peer:queue` for remote forwarding)
        #[arg(long)]
        target_queue: Option<String>,
        /// Optional remote target machine slug (prefixes --target-queue as `peer:queue`)
        #[arg(long)]
        target_machine: Option<String>,
        /// Authentication mode: hmac_sha256 | bearer | header | none
        #[arg(long, default_value = "hmac_sha256")]
        auth_mode: String,
        /// Write-only Vault secret name holding the HMAC signing key or bearer/header token
        #[arg(long)]
        secret_ref: Option<String>,
        /// HMAC signature format: github | stripe | hex | base64
        #[arg(long, default_value = "github")]
        hmac_format: String,
        /// HTTP header carrying the signature/token (e.g. X-Hub-Signature-256)
        #[arg(long)]
        signature_header: Option<String>,
        /// HTTP header carrying delivery/replay ID (e.g. X-GitHub-Delivery)
        #[arg(long)]
        replay_header: Option<String>,
        /// Maximum allowed timestamp skew in seconds for replay protection
        #[arg(long)]
        max_skew_secs: Option<u64>,
        /// Dot-path to extract from incoming JSON payload
        #[arg(long)]
        extract_path: Option<String>,
        /// Split extracted JSON array into individual queued items
        #[arg(long)]
        split_array: bool,
        /// Load Draft 2020-12 JSON Schema for payload validation from file
        #[arg(long)]
        payload_schema_file: Option<PathBuf>,
        /// Inline Draft 2020-12 JSON Schema string for payload validation
        #[arg(long)]
        payload_schema_json: Option<String>,
        /// Declarative JSON filter AST
        #[arg(long)]
        filter_json: Option<String>,
        /// Declarative JSON transform AST
        #[arg(long)]
        transform_json: Option<String>,
        /// Declarative JSON array of route rules
        #[arg(long)]
        routes_json: Option<String>,
        /// Dot-path / template for queue job idempotency deduplication
        #[arg(long)]
        idempotency_template: Option<String>,
        /// Expose this webhook through the Lattice Web Hub reverse proxy
        #[arg(long)]
        expose_via_hub: bool,
        /// Explicitly allow unauthenticated remote webhook delivery (default: false)
        #[arg(long)]
        allow_unauthenticated_remote: bool,
        /// Create webhook in disabled state
        #[arg(long)]
        disabled: bool,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List configured inbound webhooks (use --all-machines for multi-machine overview)
    List {
        #[arg(long)]
        all_machines: bool,
    },
    /// Show detailed configuration for one webhook
    Get { slug: String },
    /// Delete a webhook definition
    Delete { slug: String },
    /// Send a synthetic test payload through a webhook's filter/transform/routing pipeline
    Test {
        slug: String,
        /// Inline JSON payload string
        #[arg(long)]
        payload: Option<String>,
        /// Load JSON payload from file
        #[arg(long)]
        payload_file: Option<PathBuf>,
        /// Synthetic HTTP header (`Key:Value` or `Key=Value`, repeatable)
        #[arg(long = "header")]
        headers: Vec<String>,
        /// Evaluate pipeline without enqueuing jobs
        #[arg(long)]
        dry_run: bool,
    },
    /// Show inbound webhook HTTP server status and counters
    Status,
}

#[derive(Subcommand)]
enum FlowAction {
    /// Compile and apply a declarative YAML or JSON automation flow (`-` reads from stdin)
    Apply {
        /// Path to YAML/JSON flow manifest file, or `-` to read from stdin
        file: String,
        /// Validate and plan changes without writing resources
        #[arg(long)]
        dry_run: bool,
    },
    /// List applied declarative flows (use --all-machines for multi-machine overview)
    List {
        #[arg(long)]
        all_machines: bool,
    },
    /// Show one declarative flow and its managed resources
    Get { name: String },
    /// Delete a declarative flow (pass --cascade to also remove managed queues/adapters/webhooks/loops)
    Delete {
        name: String,
        #[arg(long)]
        cascade: bool,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Auto-register Lattice MCP into all (or selected) installed coding harnesses (Claude, Codex, OpenCode, Grok, Cursor, Antigravity)
    Install {
        /// Register into all detected coding harnesses (default when --harnesses is omitted)
        #[arg(long)]
        all: bool,
        /// Comma-separated harnesses: claude,codex,opencode,grok,cursor,agy
        #[arg(long, value_delimiter = ',')]
        harnesses: Vec<String>,
        /// MCP server name to register in harness configs (default: `team`)
        #[arg(long, default_value = "team")]
        name: String,
        /// Tool surface mode for stdio configs: `team` or `full`
        #[arg(long, default_value = "team")]
        mode: String,
        /// Transport mode: `auto` (always-on HTTP when daemon mcp.json is live, else stdio), `http`, or `stdio`
        #[arg(long, default_value = "auto")]
        transport: String,
        /// Preview target config files and actions without writing
        #[arg(long)]
        dry_run: bool,
        /// Override home directory (useful for isolated testing)
        #[arg(long, hide = true)]
        home: Option<PathBuf>,
    },
    /// Remove the Lattice MCP registration from all (or selected) coding harnesses (preserves all other MCP servers)
    Uninstall {
        /// Remove from all coding harnesses
        #[arg(long)]
        all: bool,
        /// Comma-separated harnesses: claude,codex,opencode,grok,cursor,agy
        #[arg(long, value_delimiter = ',')]
        harnesses: Vec<String>,
        /// MCP server name to remove (default: `team`)
        #[arg(long, default_value = "team")]
        name: String,
        /// Preview removals without writing
        #[arg(long)]
        dry_run: bool,
        /// Override home directory (useful for isolated testing)
        #[arg(long, hide = true)]
        home: Option<PathBuf>,
    },
    /// Show always-on daemon MCP endpoint health and registration status across all coding harnesses
    Status {
        /// MCP server name to inspect (default: `team`)
        #[arg(long, default_value = "team")]
        name: String,
        /// Override home directory (useful for isolated testing)
        #[arg(long, hide = true)]
        home: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum HookAction {
    /// Sub-millisecond fast-path unread inbox injector for Claude/Codex/Cursor/Gemini hooks
    Inbox {
        /// Seat ID (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
        /// Hook lifecycle event name (PostToolUse | UserPromptSubmit | Stop)
        #[arg(long, default_value = "PostToolUse")]
        event: String,
    },
}

#[derive(Subcommand)]
enum MsgAction {
    /// Enqueue a durable agent-to-agent message (local or remote `--to-machine`)
    Send {
        /// Recipient agent name, pane address, seat ID, or `name@machine`
        to_seat: String,
        /// Message body text or JSON (optional if --body or piped stdin is supplied)
        body: Option<String>,
        /// Message body text or JSON flag alternative
        #[arg(long = "body")]
        body_flag: Option<String>,
        /// Remote peer machine hosting the recipient seat
        #[arg(long)]
        to_machine: Option<String>,
        /// Sender seat ID override (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        from: Option<String>,
        /// Isolated conversation lane (e.g. `security`, `design`, `urgent`; defaults to thread or sender)
        #[arg(long)]
        lane: Option<String>,
        /// Short message subject
        #[arg(long)]
        subject: Option<String>,
        /// Thread / correlation ID linking related messages
        #[arg(long, alias = "thread")]
        correlation_id: Option<String>,
        /// Explicit reply-to seat ID
        #[arg(long)]
        reply_to: Option<String>,
        /// Delivery priority (-100..=100; higher lanes preempt lower lanes)
        #[arg(long)]
        priority: Option<i32>,
        /// Message TTL in milliseconds
        #[arg(long)]
        ttl_ms: Option<u64>,
        /// Deliver immediately without waiting for target agent idle state (`require_idle: false`)
        #[arg(long)]
        no_wait_idle: bool,
        /// Store strictly in the structured mailbox without raw PTY text injection
        #[arg(long)]
        mailbox_only: bool,
        /// Wake an idle interactive recipient if it is not currently waiting on its mailbox (default: true unless --no-wake or --no-reply-needed)
        #[arg(long)]
        wake: bool,
        /// Do not send an idle wake nudge to the recipient PTY (queue silently in mailbox only)
        #[arg(long)]
        no_wake: bool,
        /// Mark as closing FYI/acknowledgement so recipient hooks do not force a courtesy reply
        #[arg(long)]
        no_reply_needed: bool,
    },
    /// List messages in an agent seat's durable multi-lane inbox
    Inbox {
        /// Seat ID or name (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
        /// Filter to a specific conversation lane
        #[arg(long)]
        lane: Option<String>,
        /// Filter to a specific thread/correlation ID
        #[arg(long, alias = "correlation-id")]
        thread: Option<String>,
        /// Filter to messages from a specific sender
        #[arg(long)]
        from: Option<String>,
        /// Status filter: pending | delivered | acked | all
        #[arg(long)]
        status: Option<String>,
        /// Mark returned pending messages as acknowledged/read
        #[arg(long)]
        ack: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Event-driven zero-polling wait for incoming messages (sub-millisecond wakeup)
    Wait {
        /// Seat ID or name (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
        /// Optional lane filter
        #[arg(long)]
        lane: Option<String>,
        /// Optional thread/correlation ID filter
        #[arg(long, alias = "correlation-id")]
        thread: Option<String>,
        /// Optional sender filter
        #[arg(long)]
        from: Option<String>,
        /// Wait timeout in milliseconds (default 30000, max 120000)
        #[arg(long, default_value_t = 30000)]
        timeout_ms: u64,
        /// Keep returned messages pending instead of auto-acknowledging
        #[arg(long)]
        no_ack: bool,
    },
    /// List all live peer agents with names, states, unread counts, and native mailbox status
    Peers {
        /// Caller seat ID (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
    },
    /// Show your own seat identity, unread count, and live teammates (optionally claim a --name)
    Whoami {
        /// Caller seat ID (defaults to $LATTICE_SEAT_ID)
        #[arg(long)]
        seat: Option<String>,
        /// Optional semantic role/name to claim for your seat
        #[arg(long)]
        name: Option<String>,
    },
    /// Acknowledge receipt/completion of a durable agent message
    Ack {
        msg_id: String,
        #[arg(long)]
        seat: Option<String>,
        /// Optional JSON or text result attached to acknowledgement
        #[arg(long)]
        result: Option<String>,
    },
    /// Reply directly to an existing durable agent message (or omit msg_id to reply to last sender)
    Reply {
        /// Message ID to reply to (optional if --from or $LATTICE_SEAT_ID is set)
        in_reply_to: Option<String>,
        /// Reply body text or JSON
        #[arg(long = "body")]
        body_flag: Option<String>,
        /// Positional reply body when in_reply_to is provided
        body: Option<String>,
        #[arg(long)]
        from: Option<String>,
        /// Optional lane override (defaults to original message's lane)
        #[arg(long)]
        lane: Option<String>,
        /// Mark as closing FYI/acknowledgement so recipient hooks do not force a courtesy reply
        #[arg(long)]
        no_reply_needed: bool,
    },
    /// Query durable agent messages across seats/threads (use --all-machines for multi-machine overview)
    List {
        #[arg(long)]
        correlation_id: Option<String>,
        #[arg(long)]
        seat: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        all_machines: bool,
    },
}

#[derive(Subcommand)]
enum TlsAction {
    /// Initialize a pure-Rust TLS 1.3 mTLS Root CA + daemon/ui/cli leaf certificates (0600, never prints keys)
    Init {
        /// PKI directory (default: $LATTICE_TLS_DIR or ~/.config/lattice/tls)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Key algorithm: p256 | ed25519
        #[arg(long, default_value = "p256")]
        alg: String,
        /// Leaf certificate validity in days
        #[arg(long, default_value_t = 365)]
        days: u32,
        /// Additional SAN DNS name or IP address (repeatable)
        #[arg(long = "san")]
        sans: Vec<String>,
        /// Overwrite existing PKI files if already initialized
        #[arg(long)]
        force: bool,
    },
    /// Issue a new leaf certificate signed by the local Lattice Root CA
    Issue {
        /// Certificate role: daemon | hub | cli | peer
        role_pos: Option<String>,
        /// Certificate role flag alternative: daemon | hub | cli | peer
        #[arg(long = "role")]
        role_flag: Option<String>,
        /// Common Name & output file stem (defaults to role stem)
        #[arg(long)]
        name: Option<String>,
        /// CA directory containing ca.crt & ca.key
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Output directory for issued cert/key + ca.crt (defaults to --dir)
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Additional SAN DNS name or IP address (repeatable)
        #[arg(long = "san")]
        sans: Vec<String>,
        /// Key algorithm: p256 | ed25519
        #[arg(long, default_value = "p256")]
        alg: String,
        /// Validity in days
        #[arg(long, default_value_t = 365)]
        days: u32,
        /// Overwrite existing leaf cert/key in out-dir
        #[arg(long)]
        force: bool,
    },
    /// Validate and import an external mTLS CA/cert/key PEM bundle into tls_dir (0600) or Vault
    Import {
        #[arg(long)]
        ca: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Target role: daemon | hub | cli
        #[arg(long, default_value = "daemon")]
        role: String,
        /// Store imported PEM bundle inside the write-only encrypted Vault instead of filesystem
        #[arg(long)]
        to_vault: bool,
    },
    /// Validate local PKI, persist mTLS enabled settings (fail-shut by default), and hot-reload daemon if running
    Enable {
        /// Fail shut: reject plaintext non-mTLS connections (default when enabling mTLS)
        #[arg(long)]
        required: bool,
        /// Explicitly turn mtls_required OFF to permit plaintext/primary fallback if mTLS fails
        #[arg(long, alias = "no-require", conflicts_with = "required")]
        allow_fallback: bool,
        /// Require strict mTLS on Web Hub listener as well
        #[arg(long)]
        strict_web: bool,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Disable persistent mTLS settings on the daemon
    Disable,
    /// Atomically re-issue leaf certificate(s) under existing CA and hot-reload daemon/Hub with zero downtime
    Rotate {
        /// Target role(s) to rotate: daemon | hub | cli | all
        #[arg(long, default_value = "all")]
        role: String,
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Additional SAN DNS name or IP address (repeatable)
        #[arg(long = "san")]
        sans: Vec<String>,
        /// New certificate validity in days
        #[arg(long, default_value_t = 365)]
        days: u32,
        /// Key algorithm: p256 | ed25519
        #[arg(long, default_value = "p256")]
        alg: String,
        /// Hot-reload daemon & Hub listeners after rotating certificates (default: true)
        #[arg(long)]
        reload: bool,
        /// Skip live daemon/Hub hot-reload after rotating certificates
        #[arg(long, conflicts_with = "reload")]
        no_reload: bool,
    },
    /// Inspect local PKI certificates, mtls.json discovery, and live daemon mTLS status
    Status {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Run a live TLS 1.3 + hybrid PQC (X25519MLKEM768) mTLS handshake test (direct or via Hub --machine)
    Test {
        /// Target hostname or IP for direct mTLS test (default: 127.0.0.1; ignored when --machine is set)
        #[arg(long)]
        host: Option<String>,
        /// Target TCP port (defaults to mtls.json control_tls_port or 3479; overrides machine port when --machine is set)
        #[arg(long)]
        port: Option<u16>,
        /// Primary transport fallback port to probe when optional mTLS fails (defaults to --web-port when testing port 3479)
        #[arg(long)]
        fallback_port: Option<u16>,
        /// Path to CA certificate PEM (requires --cert and --key)
        #[arg(long)]
        ca: Option<PathBuf>,
        /// Path to client certificate PEM (requires --ca and --key)
        #[arg(long)]
        cert: Option<PathBuf>,
        /// Path to client private key PEM (requires --ca and --cert)
        #[arg(long)]
        key: Option<PathBuf>,
        /// Expected TLS server SAN hostname (defaults to --host or "localhost" for loopback)
        #[arg(long)]
        server_name: Option<String>,
        /// Pinned 64-hex SHA-256 server certificate fingerprint to verify
        #[arg(long)]
        fingerprint: Option<String>,
        /// PKI directory containing ca.crt + cli.crt/cli.key (default: $LATTICE_TLS_DIR or ~/.config/lattice/tls)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Require hybrid post-quantum key exchange (X25519MLKEM768); fail if classical-only negotiated
        #[arg(long)]
        pqc_required: bool,
    },
    /// Print step-by-step guide for mTLS cert generation, copy-paste pairing, and enterprise OpenSSL CAs
    #[command(alias = "info", alias = "how-to")]
    Guide,
    /// Generate a host PKI (if needed) + dedicated Web UI client cert as a copy-pasteable `ltmtls1:...` bundle or raw PEMs
    Pair {
        /// Friendly label for the Web UI receiving this client cert (embedded in CN=lattice-ui-<label>)
        #[arg(long, default_value = "webui")]
        label: String,
        /// Server SAN hostname the Web UI will verify (default: localhost)
        #[arg(long, default_value = "localhost")]
        san: String,
        /// mTLS listener port embedded in pairing bundle (defaults to active host mTLS port, or 3478 on headless standalone / 3479 on Web UI)
        #[arg(long)]
        mtls_port: Option<u16>,
        /// Client certificate validity in days (default: 90)
        #[arg(long, default_value_t = 90)]
        days: u32,
        /// Key algorithm: p256 | ed25519
        #[arg(long, default_value = "p256")]
        alg: String,
        /// Optional passphrase to ChaCha20-Poly1305 encrypt the `ltmtls1:...` bundle for safe copy-paste
        #[arg(long)]
        passphrase: Option<String>,
        /// Output format: bundle (ltmtls1:...) | pem (raw CA, client cert, client key blocks)
        #[arg(long, default_value = "bundle")]
        format: String,
        /// PKI directory (default: $LATTICE_TLS_DIR or ~/.config/lattice/tls)
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ProfileAction {
    /// List all built-in scenario profiles (full, homelab, pair-coding, observer, ci-runner, work, lockdown) and custom profiles
    List,
    /// Show detailed policy & transport settings for a profile (defaults to active profile)
    Show {
        /// Profile name (defaults to currently active profile)
        name: Option<String>,
    },
    /// Apply a named security & permission profile locally (local CLI only)
    Apply {
        /// Profile name (e.g. work, pair-coding, observer, ci-runner, homelab, full, lockdown)
        name: String,
    },
    /// Save the machine's current Mesh RBAC toggle set as a reusable custom profile
    Save {
        /// Custom profile name
        name: String,
        /// Optional description
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a user-saved custom profile
    Delete {
        /// Custom profile name
        name: String,
    },
}

#[derive(Subcommand)]
enum AuditAction {
    /// Show recent entries from the tamper-evident security audit log (`audit.jsonl`)
    Tail {
        /// Maximum entries to display (default: 50)
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        /// Minimum severity filter: info | warn | critical
        #[arg(long)]
        severity: Option<String>,
        /// Filter events by prefix (e.g. controller., profile., security.)
        #[arg(long)]
        event: Option<String>,
    },
    /// Cryptographically verify the entire SHA-256 hash chain of `audit.jsonl` (exits non-zero on tampering)
    Verify,
}

#[derive(Subcommand)]
enum SandboxAction {
    /// Show detected zero-CVE native OS sandbox capabilities (Linux bwrap/Landlock/seccomp, macOS Seatbelt)
    Status,
    /// Run a live adversarial escape self-test inside the host's native OS sandbox
    Test,
}

#[derive(Subcommand)]
enum PolicyAction {
    /// List Mesh RBAC policy toggles (local, --machine <peer>, or --all-machines)
    #[command(alias = "status", alias = "show")]
    List {
        /// Query local node and all connected remote mesh peers in parallel
        #[arg(long)]
        all_machines: bool,
    },
    /// Toggle a Mesh RBAC feature ON or OFF (local CLI always allowed; --machine <peer> requires policy_remote_update=on on target)
    Set {
        /// Feature key (policy_read, policy_remote_update, system_remote_upgrade, panes_view, panes_spawn, panes_input, files_read, files_write, files_upload, files_download, dags_templates, queues_expose, messaging_expose, loops_expose, adapters_expose, traces_evals_expose, memory_expose, or 'all')
        feature: String,
        /// Toggle value: on | off | true | false | 1 | 0
        value: String,
    },
    /// Reset Mesh RBAC policy toggles to defaults (16 ON + policy_remote_update=OFF; --machine <peer> requires policy_remote_update=on)
    Reset,
    /// Manage named scenario permission profiles (alias for `lattice profile`)
    #[command(alias = "profiles")]
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
}

fn parse_policy_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => Err(format!(
            "invalid policy value '{other}'; expected on | off | true | false | 1 | 0"
        )),
    }
}

async fn handle_profile_action(
    action: ProfileAction,
    runtime_dir: &Path,
    machine: Option<&str>,
    web_port: u16,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let remote_machine = normalize_remote_machine(machine);
    match action {
        ProfileAction::List => {
            let resp = if remote_machine.is_some() {
                Some(
                    call_daemon_or_remote_rpc(
                        runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "profile.list",
                        json!({}),
                    )
                    .await?,
                )
            } else if let Ok(mut client) = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await {
                match client.call("profile.list", json!({})).await {
                    Ok(v) if v.get("error").and_then(|e| e["code"].as_i64()) == Some(-32601) => None,
                    Ok(v) => Some(v),
                    Err(_) => None,
                }
            } else {
                None
            };

            if let Some(r) = resp {
                if let Some(err) = r.get("error").filter(|e| !e.is_null()) {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&r)?);
                    }
                    return Err(err["message"].as_str().unwrap_or("profile.list failed").into());
                }
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&r["result"])?);
                } else {
                    let active = r["result"]["active_profile"].as_str().unwrap_or("full");
                    println!("Lattice Security & Permission Profiles (active: {active})");
                    println!(
                        "{:<2} {:<13} {:<8} {:<10} {:<9} {:<8} {}",
                        "", "PROFILE", "TOGGLES", "PUB-DERP", "mTLS-REQ", "SANDBOX", "SCENARIO"
                    );
                    println!("{}", "-".repeat(100));
                    if let Some(arr) = r["result"]["profiles"].as_array() {
                        for p in arr {
                            let mark = if p["active"].as_bool().unwrap_or(false) { "*" } else { " " };
                            let name = p["name"].as_str().unwrap_or("");
                            let en = p["enabled_toggles"].as_u64().unwrap_or(0);
                            let tot = p["total_toggles"].as_u64().unwrap_or(17);
                            let pub_derp = if p["allow_public_derp"].as_bool().unwrap_or(false) { "allow" } else { "BLOCKED" };
                            let mtls = if p["mtls_required"].as_bool().unwrap_or(false) { "STRICT" } else { "fallback" };
                            let sb = p["sandbox_mode"].as_str().unwrap_or("standard");
                            let scen = p["scenario"].as_str().unwrap_or("");
                            println!(
                                "{mark:<2} {name:<13} {en:>2}/{tot:<5} {pub_derp:<10} {mtls:<9} {sb:<8} {scen}"
                            );
                        }
                    }
                }
            } else {
                // Offline fallback: print built-in profiles directly
                let profiles = lattice_storage::builtin_security_profiles();
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&json!({ "active_profile": "full", "profiles": profiles }))?);
                } else {
                    println!("Lattice Built-In Security & Permission Profiles (daemon offline)");
                    println!(
                        "{:<13} {:<8} {:<10} {:<9} {:<8} {}",
                        "PROFILE", "TOGGLES", "PUB-DERP", "mTLS-REQ", "SANDBOX", "SCENARIO"
                    );
                    println!("{}", "-".repeat(98));
                    for p in &profiles {
                        println!(
                            "{:<13} {:>2}/{:<5} {:<10} {:<9} {:<8} {}",
                            p.name,
                            p.mesh_policy.enabled_count(),
                            lattice_storage::MeshRbacPolicy::total_count(),
                            if p.allow_public_derp { "allow" } else { "BLOCKED" },
                            if p.mtls_required { "STRICT" } else { "fallback" },
                            p.sandbox_mode.as_str(),
                            p.scenario
                        );
                    }
                }
            }
        }
        ProfileAction::Show { name } => {
            if let Ok(mut client) = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await {
                let resp = client
                    .call("profile.get", json!({ "name": name }))
                    .await?;
                if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                    return Err(err["message"].as_str().unwrap_or("profile.get failed").into());
                }
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&resp["result"])?);
                } else {
                    let p = &resp["result"]["profile"];
                    println!("Profile: {} (active={})", p["name"].as_str().unwrap_or("?"), resp["result"]["active"].as_bool().unwrap_or(false));
                    println!("  Scenario               : {}", p["scenario"].as_str().unwrap_or(""));
                    println!("  Description            : {}", p["description"].as_str().unwrap_or(""));
                    println!("  Public DERP allowed    : {}", p["allow_public_derp"]);
                    println!("  Strict mTLS required   : {}", p["mtls_required"]);
                    println!("  Strict localhost auth  : {}", p["strict_localhost_auth"]);
                    println!("  Signed releases req    : {}", p["require_signed_release"]);
                    println!("  OS Sandbox mode        : {}", p["sandbox_mode"].as_str().unwrap_or("standard"));
                    println!("  Pair-once / window     : {} ({}s)", p["pair_once_default"], p["pair_window_secs"]);
                    println!("  Max active controllers : {}", p["max_active_controllers"]);
                    println!("  Remote upgrades        : {}", p["mesh_policy"]["system_remote_upgrade"]);
                }
            } else if let Some(prof) = lattice_storage::find_builtin_profile(name.as_deref().unwrap_or("full")) {
                println!("{}", serde_json::to_string_pretty(&prof)?);
            } else {
                return Err(format!("unknown security profile '{}'", name.as_deref().unwrap_or("?")).into());
            }
        }
        ProfileAction::Apply { name } => {
            if remote_machine.is_some() {
                return Err("Security profiles can only be applied locally via the Lattice CLI.".into());
            }
            let mut client = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await?;
            let resp = client.call("profile.apply", json!({ "name": name })).await?;
            if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                return Err(err["message"].as_str().unwrap_or("profile.apply failed").into());
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&resp["result"])?);
            } else {
                println!(
                    "Applied security profile '{}' locally ({}).",
                    resp["result"]["applied"].as_str().unwrap_or(&name),
                    resp["result"]["profile"]["scenario"].as_str().unwrap_or("")
                );
                if let Some(pol) = resp["result"].get("policy") {
                    print_policy_table(pol);
                }
            }
        }
        ProfileAction::Save { name, description } => {
            let mut client = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await?;
            let resp = client
                .call("profile.save", json!({ "name": name, "description": description }))
                .await?;
            if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                return Err(err["message"].as_str().unwrap_or("profile.save failed").into());
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&resp["result"])?);
            } else {
                println!("Saved custom security profile '{name}'.");
            }
        }
        ProfileAction::Delete { name } => {
            let mut client = ControlClient::connect_and_auth_cli(runtime_dir, "cli").await?;
            let resp = client.call("profile.delete", json!({ "name": name })).await?;
            if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                return Err(err["message"].as_str().unwrap_or("profile.delete failed").into());
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&resp["result"])?);
            } else {
                println!("Deleted custom security profile '{name}': {}", resp["result"]["deleted"]);
            }
        }
    }
    Ok(())
}

fn print_policy_table(payload: &Value) {
    let mid = payload["machine_id"].as_str().unwrap_or("local");
    let entries = payload["entries"].as_array();
    let total = entries.map(|e| e.len()).unwrap_or(17);
    let enabled = payload["enabled_count"].as_u64().unwrap_or_else(|| {
        entries
            .map(|arr| {
                arr.iter()
                    .filter(|e| e["enabled"].as_bool().unwrap_or(false))
                    .count() as u64
            })
            .unwrap_or(0)
    });
    let remote_update_on = payload["can_remote_update"]
        .as_bool()
        .or_else(|| payload["policy"]["policy_remote_update"].as_bool())
        .unwrap_or(false);
    let mut_label = if remote_update_on {
        "remote/UI updates enabled"
    } else {
        "local CLI-only mutation"
    };
    println!("Mesh RBAC Policy — {mid} ({enabled}/{total} ON, {mut_label})");
    println!(
        "{:<5}  {:<20}  {:<22}  {}",
        "STATE", "FEATURE", "CATEGORY", "DESCRIPTION"
    );
    println!("{}", "-".repeat(96));
    if let Some(arr) = entries {
        for e in arr {
            let state = if e["enabled"].as_bool().unwrap_or(true) {
                "ON"
            } else {
                "OFF"
            };
            let key = e["key"].as_str().unwrap_or("");
            let cat = e["category"].as_str().unwrap_or("");
            let desc = e["description"].as_str().unwrap_or("");
            println!("{state:<5}  {key:<20}  {cat:<22}  {desc}");
        }
    }
    if let Some(hint) = payload["updated_hint"].as_str() {
        println!("\n{hint}");
    }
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

#[derive(Clone)]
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
        if sess.is_empty()
            || sess == "."
            || sess == ".."
            || sess.contains("..")
            || !sess
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            || sess.len() > 64
        {
            return Err(format!("invalid session name: '{sess}'").into());
        }
        let state_base = lattice_core::platform::state_dir();
        let candidate = state_base.join("sessions").join(sess).join("run");
        if cfg!(target_os = "macos") {
            compact_session_runtime_dir_for_sun_path(&candidate, &default_runtime_dir(), sess, 103)
        } else {
            candidate
        }
    } else if let Ok(test_sess) = std::env::var("LATTICE_TEST_SESSION") {
        let ts = test_sess.trim();
        if !ts.is_empty() && std::env::var("LATTICE_ALLOW_LIVE").as_deref() != Ok("1") {
            if ts.len() > 64
                || !ts
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(format!("invalid LATTICE_TEST_SESSION value: '{ts}'").into());
            }
            #[cfg(unix)]
            {
                let uid = unsafe { libc::geteuid() };
                PathBuf::from(format!("/tmp/lattice-test-{uid}-{ts}"))
            }
            #[cfg(not(unix))]
            {
                std::env::temp_dir().join(format!("lattice-test-{ts}"))
            }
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

#[cfg(unix)]
type SyncBusStream = std::os::unix::net::UnixStream;

#[cfg(not(unix))]
type SyncBusStream = std::net::TcpStream;

fn connect_bus_sync(bind: &BindContext) -> std::io::Result<SyncBusStream> {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(&bind.bus_sock)
    }
    #[cfg(not(unix))]
    {
        let ep = lattice_ipc::load_local_endpoints(&bind.runtime_dir)
            .filter(|e| e.bus_port > 0)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "bus endpoint unavailable (endpoints.json missing bus_port)",
                )
            })?;
        let s = std::net::TcpStream::connect(("127.0.0.1", ep.bus_port))?;
        let _ = s.set_nodelay(true);
        Ok(s)
    }
}

fn call_session_rpc_sync_once(
    bind: &BindContext,
    method: &str,
    mut params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};

    if let Some(obj) = params.as_object_mut() {
        if let Some(ref m) = bind.machine {
            obj.insert("_machine".to_string(), Value::String(m.clone()));
        }
        if let Ok(seat_id) = std::env::var("LATTICE_SEAT_ID")
            .or_else(|_| std::env::var("LATTICE_TARGET"))
            && !seat_id.trim().is_empty()
        {
            obj.entry("_caller_seat_id".to_string())
                .or_insert_with(|| Value::String(seat_id));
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
        }
    }

    // Zero-Tokio-overhead synchronous local bus fast path (<1ms cold CLI startup!)
    if let Ok(mut stream) = connect_bus_sync(bind) {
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

    // Headless pure-Rust control.sock fast path (zero Tokio startup -> <0.5ms cold CLI!)
    let mut ctrl = SyncControlClient::new(bind.runtime_dir.clone());
    match ctrl.call(method, params.clone()) {
        Ok(parsed) => Ok(parsed),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let mut client = ControlClient::connect_and_auth_cli(&bind.runtime_dir, "cli").await?;
                Ok(client.call(method, params).await?)
            })
        }
    }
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

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: volatile write keeps the compiler from eliding secret scrubbing.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

struct ZeroizingString(String);

impl ZeroizingString {
    fn new(s: String) -> Self {
        Self(s)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        zeroize_bytes(&mut bytes);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_secret_prompt(
    bind: &BindContext,
    prompt: Option<&str>,
    title: Option<&str>,
    hint: Option<&str>,
    file: Option<&str>,
    kind: &str,
    program: Option<&str>,
    timeout_secs: u64,
    require_viewer: bool,
    status_only: bool,
) -> i32 {
    use std::io::{BufRead, BufReader, Write};
    use std::time::Duration;

    let mut stream = match connect_bus_sync(bind) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("lattice secret-prompt: cannot connect to {}: {e}", bind.bus_sock.display());
            return 3;
        }
    };

    if status_only {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "secret.status",
            "params": {}
        });
        let mut wire = match serde_json::to_vec(&req) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("lattice secret-prompt: {e}");
                return 1;
            }
        };
        wire.push(b'\n');
        if let Err(e) = stream.write_all(&wire).and_then(|_| stream.flush()) {
            eprintln!("lattice secret-prompt: {e}");
            return 3;
        }
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            eprintln!("lattice secret-prompt: empty status response");
            return 3;
        }
        let parsed: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("lattice secret-prompt: invalid status response: {e}");
                return 3;
            }
        };
        if let Some(err) = parsed.get("error") {
            eprintln!(
                "lattice secret-prompt: {}",
                err.get("message").and_then(|v| v.as_str()).unwrap_or("status error")
            );
            return 3;
        }
        let result = parsed.get("result").cloned().unwrap_or_else(|| json!({}));
        println!("{result}");
        let viewers = result.get("viewers").and_then(|v| v.as_u64()).unwrap_or(0);
        return if viewers > 0 { 0 } else { 2 };
    }

    let clamped_secs = timeout_secs.clamp(1, 600);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(clamped_secs + 5)));

    let seat_id = std::env::var("LATTICE_SEAT_ID")
        .or_else(|_| std::env::var("LATTICE_TARGET"))
        .ok()
        .filter(|s| !s.trim().is_empty());
    let pane_id = std::env::var("LATTICE_PANE_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string());
    let caller_pid = lattice_core::platform::parent_pid();

    let mut params = serde_json::Map::new();
    if let Some(p) = prompt {
        params.insert("prompt".to_string(), Value::String(p.to_string()));
    }
    if let Some(t) = title {
        params.insert("title".to_string(), Value::String(t.to_string()));
    }
    if let Some(h) = hint {
        params.insert("hint".to_string(), Value::String(h.to_string()));
    }
    if let Some(f) = file {
        params.insert("file".to_string(), Value::String(f.to_string()));
    }
    params.insert("kind".to_string(), Value::String(kind.to_string()));
    if let Some(prog) = program {
        params.insert("program".to_string(), Value::String(prog.to_string()));
    }
    params.insert("timeout_ms".to_string(), Value::from(clamped_secs * 1000));
    params.insert("require_viewer".to_string(), Value::Bool(require_viewer));
    params.insert("caller_pid".to_string(), Value::from(caller_pid));
    if let Some(s) = seat_id {
        params.insert("seat_id".to_string(), Value::String(s));
    }
    if let Some(p) = pane_id {
        params.insert("pane_id".to_string(), Value::String(p));
    }
    if let Some(c) = cwd {
        params.insert("cwd".to_string(), Value::String(c));
    }

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "secret.prompt",
        "params": Value::Object(params),
    });
    let mut wire = match serde_json::to_vec(&req) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("lattice secret-prompt: {e}");
            return 1;
        }
    };
    wire.push(b'\n');
    if let Err(e) = stream.write_all(&wire).and_then(|_| stream.flush()) {
        eprintln!("lattice secret-prompt: {e}");
        return 3;
    }

    let mut reader = BufReader::new(stream);
    let mut raw_line = Vec::with_capacity(256);
    let read_res = reader.read_until(b'\n', &mut raw_line);
    let exit_code = match read_res {
        Ok(0) => {
            eprintln!("lattice secret-prompt: connection closed before answer");
            3
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut {
                eprintln!("lattice secret-prompt: timed out waiting for answer");
                124
            } else {
                eprintln!("lattice secret-prompt: {e}");
                3
            }
        }
        Ok(_) => {
            let trimmed = String::from_utf8_lossy(&raw_line);
            let parsed: Value = match serde_json::from_str(trimmed.trim()) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("lattice secret-prompt: invalid response: {e}");
                    zeroize_bytes(&mut raw_line);
                    return 3;
                }
            };
            if let Some(err) = parsed.get("error") {
                eprintln!(
                    "lattice secret-prompt: {}",
                    err.get("message").and_then(|v| v.as_str()).unwrap_or("request failed")
                );
                zeroize_bytes(&mut raw_line);
                return 3;
            }
            let result = parsed.get("result").unwrap_or(&Value::Null);
            let status = result.get("status").and_then(|v| v.as_str()).unwrap_or("");
            match status {
                "submitted" => {
                    if let Some(secret_str) = result.get("secret").and_then(|v| v.as_str()) {
                        let mut secret_bytes = secret_str.as_bytes().to_vec();
                        let stdout = std::io::stdout();
                        let mut out = stdout.lock();
                        let write_ok = out
                            .write_all(&secret_bytes)
                            .and_then(|_| out.write_all(b"\n"))
                            .and_then(|_| out.flush())
                            .is_ok();
                        zeroize_bytes(&mut secret_bytes);
                        if write_ok { 0 } else { 1 }
                    } else {
                        1
                    }
                }
                "cancelled" => 1,
                "no_viewer" => {
                    eprintln!("lattice secret-prompt: no Lattice Web UI viewer is connected");
                    2
                }
                "timeout" => {
                    eprintln!("lattice secret-prompt: timed out waiting for answer");
                    124
                }
                _ => {
                    let msg = result
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("secret prompt unavailable");
                    eprintln!("lattice secret-prompt: {msg}");
                    3
                }
            }
        }
    };
    zeroize_bytes(&mut raw_line);
    exit_code
}

fn run_events_stream(bind: &BindContext) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = connect_bus_sync(bind)?;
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
    let mut write_sock = connect_bus_sync(bind)?;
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

struct SyncControlClient {
    runtime_dir: PathBuf,
    mcp_seat_id: Option<String>,
    stream: Option<SyncBusStream>,
    reader: Option<std::io::BufReader<SyncBusStream>>,
    seq: u64,
}

impl SyncControlClient {
    fn new(runtime_dir: PathBuf) -> Self {
        Self {
            runtime_dir,
            mcp_seat_id: None,
            stream: None,
            reader: None,
            seq: 0,
        }
    }

    fn new_for_mcp(runtime_dir: PathBuf, seat_id: Option<String>) -> Self {
        Self {
            runtime_dir,
            mcp_seat_id: seat_id,
            stream: None,
            reader: None,
            seq: 0,
        }
    }

    fn connect(&mut self) -> Result<(), String> {
        use std::io::{BufRead, BufReader, Write};
        #[cfg(unix)]
        let mut s = std::os::unix::net::UnixStream::connect(self.runtime_dir.join("control.sock"))
            .map_err(|e| format!("control.sock connect failed: {e}"))?;
        #[cfg(not(unix))]
        let mut s = {
            let ep = lattice_ipc::load_local_endpoints(&self.runtime_dir)
                .filter(|e| e.control_port > 0)
                .ok_or_else(|| "control endpoint unavailable".to_string())?;
            let st = std::net::TcpStream::connect(("127.0.0.1", ep.control_port))
                .map_err(|e| format!("control tcp connect failed: {e}"))?;
            let _ = st.set_nodelay(true);
            st
        };
        let token = std::fs::read_to_string(self.runtime_dir.join("control.token"))
            .map(|t| t.trim().to_string())
            .unwrap_or_default();
        let mut reader = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
        self.seq += 1;
        let mut auth_params = json!({ "role": "cli", "control_token": token });
        if let Some(ref sid) = self.mcp_seat_id {
            auth_params["client_name"] = json!("lattice-mcp");
            auth_params["mcp_seat_id"] = json!(sid);
        }
        let auth = json!({
            "jsonrpc": "2.0",
            "id": self.seq,
            "method": "auth.hello",
            "params": auth_params
        });
        let mut wire = serde_json::to_string(&auth).map_err(|e| e.to_string())?;
        wire.push('\n');
        s.write_all(wire.as_bytes()).map_err(|e| e.to_string())?;
        s.flush().map_err(|e| e.to_string())?;
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
        let parsed: Value = serde_json::from_str(resp_line.trim()).unwrap_or(Value::Null);
        if let Some(err) = parsed.get("error") {
            return Err(format!("control.sock auth failed: {err}"));
        }
        self.stream = Some(s);
        self.reader = Some(reader);
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        use std::io::{BufRead, Write};
        for attempt in 0..2 {
            if self.stream.is_none() {
                self.connect()?;
            }
            self.seq += 1;
            let req = json!({
                "jsonrpc": "2.0",
                "id": self.seq,
                "method": method,
                "params": params
            });
            let mut wire = serde_json::to_string(&req).map_err(|e| e.to_string())?;
            wire.push('\n');
            let send_res = (|| -> std::io::Result<String> {
                let s = self.stream.as_mut().unwrap();
                s.write_all(wire.as_bytes())?;
                s.flush()?;
                let r = self.reader.as_mut().unwrap();
                let mut line = String::new();
                let n = r.read_line(&mut line)?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "control.sock closed",
                    ));
                }
                Ok(line)
            })();
            match send_res {
                Ok(line) => {
                    let parsed: Value = serde_json::from_str(line.trim())
                        .unwrap_or_else(|_| json!({"error":{"message":"invalid daemon JSON"}}));
                    return Ok(parsed);
                }
                Err(e) => {
                    self.stream = None;
                    self.reader = None;
                    if attempt == 1 {
                        return Err(format!("control.sock RPC '{method}' failed: {e}"));
                    }
                }
            }
        }
        Err("control.sock unreachable".to_string())
    }
}

fn sanitize_hook_seat_filename(seat_id: &str) -> String {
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

/// Ultra-fast zero-PTY inbox hook for Claude Code / Codex / Cursor / Gemini.
/// Fast-path: checks 8-byte `<runtime_dir>/inbox-seq/<seat>.seq` vs `.seen` (<1 ms no-op when empty).
/// Only opens `control.sock` when unread messages actually exist!
fn run_hook_inbox(
    bind: &BindContext,
    seat_arg: Option<String>,
    event: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Read;

    let seat_id = seat_arg
        .or_else(|| std::env::var("LATTICE_SEAT_ID").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(seat_id) = seat_id else {
        return Ok(());
    };

    // Guard against infinite Stop-hook loops by inspecting stdin JSON when available.
    let mut stop_hook_active = false;
    if event.eq_ignore_ascii_case("Stop") && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let mut buf = String::new();
        let _ = std::io::Read::take(std::io::stdin(), 65536).read_to_string(&mut buf);
        if let Ok(v) = serde_json::from_str::<Value>(buf.trim())
            && v.get("stop_hook_active").and_then(|b| b.as_bool()) == Some(true)
        {
            stop_hook_active = true;
        }
    }
    if stop_hook_active {
        return Ok(());
    }

    let safe_name = sanitize_hook_seat_filename(&seat_id);
    let seq_dir = bind.runtime_dir.join("inbox-seq");
    let seq_path = seq_dir.join(format!("{safe_name}.seq"));
    let seen_path = seq_dir.join(format!("{safe_name}.seen"));

    let cur_seq: u64 = std::fs::read_to_string(&seq_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if cur_seq == 0 {
        return Ok(());
    }
    let seen_seq: u64 = std::fs::read_to_string(&seen_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if cur_seq <= seen_seq {
        return Ok(());
    }

    let mut ctrl = SyncControlClient::new(bind.runtime_dir.clone());
    let resp = match ctrl.call(
        "msg.inbox",
        json!({
            "seat_id": seat_id,
            "status": "pending",
            "auto_ack": true,
            "limit": 20,
        }),
    ) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let _ = lattice_core::platform::write_private_atomic(
        &seen_path,
        format!("{cur_seq}\n").as_bytes(),
    );

    let msgs = resp
        .get("result")
        .and_then(|r| r.get("messages"))
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();
    if msgs.is_empty() {
        return Ok(());
    }
    // On Stop hook: never block on courtesy-only `no_reply_needed` messages (prevents ping-pong loops!).
    if event.eq_ignore_ascii_case("Stop")
        && msgs
            .iter()
            .all(|m| m["payload"]["_no_reply_needed"].as_bool().unwrap_or(false))
    {
        return Ok(());
    }

    let mut summary_lines = Vec::with_capacity(msgs.len() + 2);
    summary_lines.push(format!(
        "You received {} new message(s) from teammates:",
        msgs.len()
    ));
    for m in &msgs {
        let from_name = m["from_name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| m["from_seat"].as_str())
            .unwrap_or("teammate");
        let from_seat = m["from_seat"].as_str().unwrap_or("");
        let mid = m["msg_id"].as_str().unwrap_or("");
        let lane = m["lane"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| m["payload"]["_lane"].as_str())
            .unwrap_or("");
        let subj = m["subject"].as_str().unwrap_or("");
        let body = m["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| m["payload"].to_string());
        let sender_tag = if !from_seat.is_empty() && from_seat != from_name {
            format!("{from_name} ({from_seat})")
        } else {
            from_name.to_string()
        };
        let header = if !subj.is_empty() {
            format!("- [from={sender_tag} | lane={lane} | msg_id={mid} | subject={subj}]: {body}")
        } else {
            format!("- [from={sender_tag} | lane={lane} | msg_id={mid}]: {body}")
        };
        summary_lines.push(header);
    }
    summary_lines.push(
        "Use your `reply_message` (passing `msg_id`) or `send_message` tool to respond cleanly on the right lane."
            .to_string(),
    );
    let formatted = summary_lines.join("\n");

    let out = if event.eq_ignore_ascii_case("Stop") {
        json!({
            "decision": "block",
            "reason": formatted,
        })
    } else {
        json!({
            "hookSpecificOutput": {
                "hookEventName": event,
                "additionalContext": formatted,
            }
        })
    };
    println!("{out}");
    Ok(())
}

fn mcp_supported_harnesses() -> &'static [&'static str] {
    &["claude", "codex", "opencode", "grok", "cursor", "agy"]
}

fn mcp_config_path_for(home: &Path, harness: &str) -> PathBuf {
    match harness {
        "claude" => home.join(".claude.json"),
        "codex" => home.join(".codex").join("config.toml"),
        "opencode" => {
            let dir = home.join(".config").join("opencode");
            let jsonc = dir.join("opencode.jsonc");
            if jsonc.exists() {
                jsonc
            } else {
                dir.join("opencode.json")
            }
        }
        "grok" => home.join(".grok").join("config.toml"),
        "cursor" => home.join(".cursor").join("mcp.json"),
        "agy" => home.join(".gemini").join("config").join("mcp_config.json"),
        _ => home.join(format!(".{harness}-mcp.json")),
    }
}

fn load_always_on_mcp_manifest(runtime_dir: &Path) -> Option<(String, String, u16)> {
    let raw = std::fs::read_to_string(runtime_dir.join("mcp.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let url = v["url"].as_str()?.trim().to_string();
    let token = v["token"].as_str()?.trim().to_string();
    let port = v["port"].as_u64().unwrap_or(0) as u16;
    if url.is_empty() || token.is_empty() || port == 0 {
        return None;
    }
    // Quick TCP loopback check (<1ms) to ensure the daemon HTTP MCP endpoint is actually listening
    let alive = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(80),
    )
    .is_ok();
    alive.then_some((url, token, port))
}

const BUILTIN_LATTICE_SKILL_MD: &str = r#"---
name: lattice
description: Manage live Lattice Task DAGs, Controller-spawned background Seat Agents, persistent terminal Pane Agents, ultra-low-latency 4-way messaging, file sync, queues, webhooks, and headless code execution via Lattice MCP tools or CLI.
---
<!-- lattice-builtin-skill:v2 -->
# Lattice Agent Operating Guide

## 1. Clear Mental Model: Pane Agents vs Seat Agents vs Messaging
- **Pane Agents (`kind: "pane"`, tools: `pane_open`, `pane_run`, `pane_read`, `pane_close`, `pane_write_file`)**: Persistent, visible terminal tabs/splits for interactive shells, dev servers, or long-lived human-facing sessions.
- **Seat Agents (`kind: "seat"`, tools: `seat_spawn`, `seat_list`, `seat_status`, `seat_wait`, `seat_read`, `seat_stop`)**: Headless, task-scoped background AI workers that ANY Pane Agent acting as a Controller can spin up in parallel (just like the Orchestrator, locally or remotely via `machine`, optionally with `workspace_mode: "isolated_worktree"`). Seat Agents wire Lattice MCP automatically, deliver their final result directly to your inbox on lane `seat:<role>`, and **auto-shutdown immediately on completion** (zero tab clutter, zero idle RAM leak). **NEVER use `schedule` timers or `sleep` polling loops** to check Seat Agents — always use `seat_wait` / `lattice seat wait <ids...> --all` (or `seat_spawn(wait=true)` / `wait_for_message`) for instant `<1ms` event-driven wakeup!
- **Unified 4-Way Messaging (`whoami`, `list_teammates`, `send_message`, `reply_message`, `broadcast_message`, `bubble`, `check_inbox`, `inbox_peek`, `wait_for_message`)**: Sub-ms structured bus across ALL Pane Agents and live Seat Agents (`Pane↔Pane`, `Pane↔Seat`, `Seat↔Seat`, local or `name@machine`). Never use `pane_run` or shell commands to message agents.

## 2. Acting as a Controller (Spawning & Supervising Seat Agents)
- Fan out parallel background workers: `seat_spawn(role="reviewer", prompt="...", workspace_mode="isolated_worktree")` (or `machine="pop-os"` for remote offload; pass `wait=true` for a single synchronous call).
- Collect results without polling: `seat_wait(seat_ids=[...], wait_all=true)` OR `wait_for_message(min_messages=N)` (results auto-arrive on `seat:<role>` lanes).
- Inspect or stop: `seat_list(mine_only=true)`, `seat_status(seat_id="...")`, `seat_read(seat_id="...")`, `seat_stop(seat_id="...")`.
- CLI equivalents: `lattice seat spawn --role <r> --prompt "..." [--wait] [--machine <m>]`, `lattice seat list`, `lattice seat status <id>`, `lattice seat wait <id...>`, `lattice seat read <id>`, `lattice seat stop <id>`.

## 3. Identity & Multi-Agent Messaging (`team` MCP)
- Call `whoami(name="<role>")` first. On shared MCP sessions (`multiplexed_session: true`), pass `as_seat: "<seat_id>"` on `send_message`, `check_inbox`, `inbox_peek`, `wait_for_message`, and `list_teammates`.
- `list_teammates(compact=true)` returns live peers tagged explicitly with `kind: "pane" | "seat" | "orchestrator" | "virtual_mcp"` and `parent_seat`.

## 4. Live Task DAGs (`dag_*` MCP & `lattice dag`)
- NEVER print ASCII/Mermaid DAG diagrams instead of managing the live DAG.
- `dag_create(name="...", nodes="spec:Spec,code:Code>spec,test:Test>code,ship:Ship>test")`
- `dag_batch` accepts a structured JSON array `[{"action":"run","node":"spec","result":"ok"}]` OR shorthand `run:spec="ok",run:code=green` (`dry_run: true` validates without mutating).
- `dag_status`, `dag_list`, `dag_inspect`, `dag_export(format="mermaid"|"json")`, `dag_artifact_attach`, `dag_delete`.

## 5. Non-Disruptive Pane Read-Back, Sync Execution & Mesh Tools
- `pane_read(target="...", source="recent_unwrapped", logical_lines=true, strip_chrome=true)` reads 10,000-line scrollback or passive alt-screen history with ZERO scrolling (supports `query` + `context_lines` and `machine`).
- `pane_run(target="...", command="...", wait_ms=5000)` waits synchronously for command completion and returns `{ completed, exit_code, output, elapsed_ms }`.
- `file_sync` / `pane_write_file`, `code_exec` / `test_run`, `diff_review`, `service_probe` / `http_request`, `benchmark_run`, `webhook_*`, and `queue_*` are available natively on the orchestrator MCP endpoint (`?mode=orchestrator`).
"#;

fn install_builtin_lattice_skill(home_dir: &Path) -> Vec<String> {
    let mut installed = Vec::new();
    let mut skill_dirs = vec![home_dir.join(".agents").join("skills").join("lattice")];
    if home_dir.join(".claude").exists() {
        skill_dirs.push(home_dir.join(".claude").join("skills").join("lattice"));
    }
    if home_dir.join(".gemini").join("config").exists() {
        skill_dirs.push(
            home_dir
                .join(".gemini")
                .join("config")
                .join("skills")
                .join("lattice"),
        );
    }
    for dir in skill_dirs {
        let skill_path = dir.join("SKILL.md");
        // Never overwrite a user-authored custom skill; only create if missing or Lattice-managed.
        let can_write = match std::fs::read_to_string(&skill_path) {
            Err(_) => true,
            Ok(existing) => existing.contains("<!-- lattice-builtin-skill:"),
        };
        if can_write
            && lattice_core::platform::ensure_private_dir(&dir).is_ok()
            && lattice_core::platform::write_private_atomic(
                &skill_path,
                BUILTIN_LATTICE_SKILL_MD.as_bytes(),
            )
            .is_ok()
        {
            installed.push(skill_path.display().to_string());
        }
    }
    installed
}

fn toml_upsert_mcp_section(content: &str, name: &str, section_lines: &[String]) -> String {
    let header = format!("[mcp_servers.{name}]");
    let sub_prefix = format!("[mcp_servers.{name}.");
    let mut out = Vec::new();
    let mut skipping = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed == header || trimmed.starts_with(&sub_prefix) {
                skipping = true;
                continue;
            } else {
                skipping = false;
            }
        }
        if !skipping {
            out.push(line.to_string());
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if !out.is_empty() {
        out.push(String::new());
    }
    out.extend(section_lines.iter().cloned());
    out.push(String::new());
    out.join("\n")
}

fn toml_remove_mcp_section(content: &str, name: &str) -> (String, bool) {
    let header = format!("[mcp_servers.{name}]");
    let sub_prefix = format!("[mcp_servers.{name}.");
    let mut out = Vec::new();
    let mut skipping = false;
    let mut removed = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed == header || trimmed.starts_with(&sub_prefix) {
                skipping = true;
                removed = true;
                continue;
            } else {
                skipping = false;
            }
        }
        if !skipping {
            out.push(line.to_string());
        }
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() && !joined.ends_with('\n') {
        joined.push('\n');
    }
    (joined, removed)
}

fn toml_has_mcp_section(content: &str, name: &str) -> bool {
    let header = format!("[mcp_servers.{name}]");
    content.lines().any(|l| l.trim() == header)
}

fn run_mcp_manage(
    bind: &BindContext,
    action: &McpAction,
    json_mode: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolve_home = |h: &Option<PathBuf>| -> PathBuf {
        h.clone()
            .or_else(lattice_core::platform::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let lattice_bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(String::from))
        .unwrap_or_else(|| "lattice".to_string());
    let always_on = load_always_on_mcp_manifest(&bind.runtime_dir);

    match action {
        McpAction::Install {
            all: _,
            harnesses,
            name,
            mode,
            transport,
            dry_run,
            home,
        } => {
            let home_dir = resolve_home(home);
            let targets: Vec<String> = if harnesses.is_empty() {
                mcp_supported_harnesses().iter().map(|s| s.to_string()).collect()
            } else {
                let mut v = Vec::new();
                for h in harnesses {
                    let norm = h.trim().to_ascii_lowercase();
                    if mcp_supported_harnesses().contains(&norm.as_str()) {
                        v.push(norm);
                    } else {
                        return Err(format!(
                            "unknown harness '{h}'; supported: {}",
                            mcp_supported_harnesses().join(", ")
                        )
                        .into());
                    }
                }
                v
            };
            let use_http = match transport.trim().to_ascii_lowercase().as_str() {
                "http" => {
                    if always_on.is_none() {
                        return Err("always-on daemon HTTP MCP is not running (`mcp.json` unreachable); start `lattice up` or pass --transport stdio".into());
                    }
                    true
                }
                "stdio" => false,
                _ => always_on.is_some(),
            };

            let mut results = Vec::new();
            for h in &targets {
                let cfg_path = mcp_config_path_for(&home_dir, h);
                let effective_transport = if use_http { "http" } else { "stdio" };
                if !*dry_run {
                    if let Some(parent) = cfg_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    match h.as_str() {
                        "claude" | "cursor" | "agy" => {
                            let mut doc: Value = std::fs::read_to_string(&cfg_path)
                                .ok()
                                .and_then(|s| serde_json::from_str(&s).ok())
                                .filter(|v: &Value| v.is_object())
                                .unwrap_or_else(|| json!({}));
                            if !doc.get("mcpServers").is_some_and(|v| v.is_object()) {
                                doc["mcpServers"] = json!({});
                            }
                            let entry = if effective_transport == "http"
                                && let Some((ref url, ref tok, _)) = always_on
                            {
                                json!({
                                    "type": "http",
                                    "url": url,
                                    "headers": { "Authorization": format!("Bearer {tok}") }
                                })
                            } else {
                                json!({
                                    "command": lattice_bin,
                                    "args": ["mcp", "--mode", mode]
                                })
                            };
                            doc["mcpServers"][name] = entry;
                            let bytes = serde_json::to_vec_pretty(&doc)?;
                            lattice_core::platform::write_private_atomic(&cfg_path, &bytes)?;
                        }
                        "opencode" => {
                            let mut doc: Value = std::fs::read_to_string(&cfg_path)
                                .ok()
                                .and_then(|s| serde_json::from_str(&s).ok())
                                .filter(|v: &Value| v.is_object())
                                .unwrap_or_else(|| json!({}));
                            if !doc.get("mcp").is_some_and(|v| v.is_object()) {
                                doc["mcp"] = json!({});
                            }
                            let entry = if effective_transport == "http"
                                && let Some((ref url, ref tok, _)) = always_on
                            {
                                let sep = if url.contains('?') { '&' } else { '?' };
                                let full_url = if mode.eq_ignore_ascii_case("orchestrator")
                                    && !url.contains("mode=")
                                {
                                    format!("{url}{sep}mode=orchestrator")
                                } else {
                                    url.clone()
                                };
                                json!({
                                    "type": "remote",
                                    "url": full_url,
                                    "headers": {
                                        "Authorization": format!("Bearer {tok}"),
                                        "X-Lattice-Seat": "{env:LATTICE_SEAT_ID}"
                                    },
                                    "enabled": true
                                })
                            } else {
                                json!({
                                    "type": "local",
                                    "command": [lattice_bin, "mcp", "--mode", mode],
                                    "enabled": true
                                })
                            };
                            doc["mcp"][name] = entry;
                            let bytes = serde_json::to_vec_pretty(&doc)?;
                            lattice_core::platform::write_private_atomic(&cfg_path, &bytes)?;
                        }
                        "codex" | "grok" => {
                            let existing = std::fs::read_to_string(&cfg_path).unwrap_or_default();
                            let section = if effective_transport == "http"
                                && let Some((ref url, ref tok, _)) = always_on
                            {
                                vec![
                                    format!("[mcp_servers.{name}]"),
                                    format!("url = {}", serde_json::to_string(url)?),
                                    format!("[mcp_servers.{name}.http_headers]"),
                                    format!(
                                        "Authorization = {}",
                                        serde_json::to_string(&format!("Bearer {tok}"))?
                                    ),
                                ]
                            } else {
                                vec![
                                    format!("[mcp_servers.{name}]"),
                                    format!("command = {}", serde_json::to_string(&lattice_bin)?),
                                    format!(
                                        "args = [\"mcp\", \"--mode\", {}]",
                                        serde_json::to_string(mode)?
                                    ),
                                ]
                            };
                            let updated = toml_upsert_mcp_section(&existing, name, &section);
                            lattice_core::platform::write_private_atomic(
                                &cfg_path,
                                updated.as_bytes(),
                            )?;
                        }
                        _ => {}
                    }
                }
                results.push(json!({
                    "harness": h,
                    "path": cfg_path.display().to_string(),
                    "name": name,
                    "transport": effective_transport,
                    "dry_run": dry_run,
                    "installed": true,
                }));
            }
            let skill_paths = if !*dry_run {
                install_builtin_lattice_skill(&home_dir)
            } else {
                Vec::new()
            };
            let out = json!({
                "ok": true,
                "name": name,
                "always_on_http_url": always_on.as_ref().map(|(u, _, _)| u),
                "harnesses": results,
                "skills_installed": skill_paths,
            });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Installed Lattice MCP '{}' across {} harness(es){}:",
                    name,
                    results.len(),
                    if *dry_run { " [dry-run]" } else { "" }
                );
                for r in &results {
                    println!(
                        "  - {:<10} [{}] -> {}",
                        r["harness"].as_str().unwrap_or(""),
                        r["transport"].as_str().unwrap_or(""),
                        r["path"].as_str().unwrap_or(""),
                    );
                }
            }
        }
        McpAction::Uninstall {
            all: _,
            harnesses,
            name,
            dry_run,
            home,
        } => {
            let home_dir = resolve_home(home);
            let targets: Vec<String> = if harnesses.is_empty() {
                mcp_supported_harnesses().iter().map(|s| s.to_string()).collect()
            } else {
                harnesses.iter().map(|h| h.trim().to_ascii_lowercase()).collect()
            };
            let mut results = Vec::new();
            for h in &targets {
                let cfg_path = mcp_config_path_for(&home_dir, h);
                let mut removed = false;
                if cfg_path.exists() {
                    match h.as_str() {
                        "claude" | "cursor" | "agy" => {
                            if let Ok(raw) = std::fs::read_to_string(&cfg_path)
                                && let Ok(mut doc) = serde_json::from_str::<Value>(&raw)
                                && let Some(obj) = doc.get_mut("mcpServers").and_then(|v| v.as_object_mut())
                                && obj.remove(name).is_some()
                            {
                                removed = true;
                                if !*dry_run {
                                    let bytes = serde_json::to_vec_pretty(&doc)?;
                                    lattice_core::platform::write_private_atomic(&cfg_path, &bytes)?;
                                }
                            }
                        }
                        "opencode" => {
                            if let Ok(raw) = std::fs::read_to_string(&cfg_path)
                                && let Ok(mut doc) = serde_json::from_str::<Value>(&raw)
                                && let Some(obj) = doc.get_mut("mcp").and_then(|v| v.as_object_mut())
                                && obj.remove(name).is_some()
                            {
                                removed = true;
                                if !*dry_run {
                                    let bytes = serde_json::to_vec_pretty(&doc)?;
                                    lattice_core::platform::write_private_atomic(&cfg_path, &bytes)?;
                                }
                            }
                        }
                        "codex" | "grok" => {
                            if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
                                let (updated, did_remove) = toml_remove_mcp_section(&raw, name);
                                if did_remove {
                                    removed = true;
                                    if !*dry_run {
                                        lattice_core::platform::write_private_atomic(
                                            &cfg_path,
                                            updated.as_bytes(),
                                        )?;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                results.push(json!({
                    "harness": h,
                    "path": cfg_path.display().to_string(),
                    "removed": removed,
                    "dry_run": dry_run,
                }));
            }
            let out = json!({ "ok": true, "name": name, "harnesses": results });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Uninstalled Lattice MCP '{}' across harnesses:", name);
                for r in &results {
                    println!(
                        "  - {:<10} removed={} ({})",
                        r["harness"].as_str().unwrap_or(""),
                        r["removed"].as_bool().unwrap_or(false),
                        r["path"].as_str().unwrap_or(""),
                    );
                }
            }
        }
        McpAction::Status { name, home } => {
            let home_dir = resolve_home(home);
            let mut rows = Vec::new();
            for h in mcp_supported_harnesses() {
                let cfg_path = mcp_config_path_for(&home_dir, h);
                let registered = if !cfg_path.exists() {
                    false
                } else {
                    match *h {
                        "claude" | "cursor" | "agy" => std::fs::read_to_string(&cfg_path)
                            .ok()
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                            .is_some_and(|v| v.get("mcpServers").and_then(|m| m.get(name)).is_some()),
                        "opencode" => std::fs::read_to_string(&cfg_path)
                            .ok()
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                            .is_some_and(|v| v.get("mcp").and_then(|m| m.get(name)).is_some()),
                        "codex" | "grok" => std::fs::read_to_string(&cfg_path)
                            .ok()
                            .is_some_and(|s| toml_has_mcp_section(&s, name)),
                        _ => false,
                    }
                };
                rows.push(json!({
                    "harness": h,
                    "config_exists": cfg_path.exists(),
                    "registered": registered,
                    "path": cfg_path.display().to_string(),
                }));
            }
            let out = json!({
                "ok": true,
                "name": name,
                "always_on_http": always_on.as_ref().map(|(url, _, port)| json!({
                    "live": true,
                    "url": url,
                    "port": port,
                })).unwrap_or_else(|| json!({ "live": false })),
                "harnesses": rows,
            });
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                if let Some((ref url, _, _)) = always_on {
                    println!("Always-On Daemon MCP: LIVE at {url}");
                } else {
                    println!("Always-On Daemon MCP: offline (start `lattice up` or `lattice daemon start`)");
                }
                println!("Harness Registrations (server='{name}'):");
                for r in &rows {
                    println!(
                        "  - {:<10} registered={:<5} ({})",
                        r["harness"].as_str().unwrap_or(""),
                        r["registered"].as_bool().unwrap_or(false),
                        r["path"].as_str().unwrap_or(""),
                    );
                }
            }
        }
    }
    Ok(())
}

fn run_rust_mcp_stdio(
    bind: &BindContext,
    mode: &str,
    seat_override: Option<String>,
    read_only: bool,
    only: Option<String>,
    exclude: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader, Write};

    let caller_seat: Option<String> = seat_override
        .or_else(|| std::env::var("LATTICE_SEAT_ID").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let team_mode = mode.trim().eq_ignore_ascii_case("team");

    // Backend routing tag: `true` = pure-Rust daemon `control.sock`, `false` = Node `bus.sock`
    let team_tools: Vec<(&str, &str, bool, bool, Value)> = vec![
        ("whoami", "msg.whoami", true, true, json!({
            "name": "whoami",
            "description": "Identify your own seat name, role, workspace, unread inbox count, and all currently online teammates. Call this first when collaborating with teammates. Optionally pass `name` to claim a clear role name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Optional semantic role/name to claim for yourself (e.g. 'architect', 'backend', 'security', 'ux')." }
                }
            }
        })),
        ("list_teammates", "msg.peers", true, true, json!({
            "name": "list_teammates",
            "description": "List live teammate agents currently online in your workspace (or across all workspaces with `scope: 'all'`) with semantic names, seat IDs, status (idle/working/waiting_for_message), unread counts, and addresses so you can message them directly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_self": { "type": "boolean", "description": "Include your own entry in the list (default: true)." },
                    "scope": { "type": "string", "enum": ["workspace", "all"], "description": "Filter to current workspace teammates (default: 'workspace') or list all workspaces ('all')." }
                }
            }
        })),
        ("send_message", "msg.send", false, true, json!({
            "name": "send_message",
            "description": "Send a direct, structured, ultra-low-latency message to a teammate by name, role, seat ID, pane address, or `name@machine`. Supports arbitrary multiline Markdown/JSON/code and isolated multi-lane conversations (`lane`, `thread_id`, `priority`). Never use shell commands to message teammates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "to": { "type": "string", "description": "Recipient teammate name, role, seat ID, pane address, or `name@machine`." },
                    "message": { "type": "string", "description": "Full message text (multiline Markdown, code, or JSON supported losslessly)." },
                    "subject": { "type": "string", "description": "Optional concise topic/subject line." },
                    "lane": { "type": "string", "description": "Optional isolated conversation lane (e.g. 'design', 'security', 'urgent'). Defaults to thread or sender so concurrent senders never collide." },
                    "thread_id": { "type": "string", "description": "Optional thread/correlation ID to group a multi-turn discussion." },
                    "priority": { "type": "integer", "description": "Optional priority (-100..100, default 0). Higher-priority lanes sort ahead of lower ones." },
                    "no_reply_needed": { "type": "boolean", "description": "Set true on final closing acknowledgements so the recipient knows no further reply is needed (avoids courtesy ping-pong loops)." }
                },
                "required": ["to", "message"]
            }
        })),
        ("check_inbox", "msg.inbox", true, true, json!({
            "name": "check_inbox",
            "description": "Read unread messages sent to you by teammates as clean structured JSON grouped fairly across conversation lanes (with `lanes` summary and `other_lanes_unread` so concurrent senders never collide or starve each other).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lane": { "type": "string", "description": "Optional filter to read only one conversation lane (other unread lanes are still summarized in `other_lanes_unread`)." },
                    "from": { "type": "string", "description": "Optional filter by sender name/seat." },
                    "thread_id": { "type": "string", "description": "Optional filter by thread ID." },
                    "unread_only": { "type": "boolean", "description": "If true (default), return only unread pending messages; if false, include previously read messages." },
                    "mark_read": { "type": "boolean", "description": "If true (default), mark returned unread messages as read." },
                    "limit": { "type": "integer", "description": "Max messages to return (default 20)." }
                }
            }
        })),
        ("wait_for_message", "msg.wait", true, true, json!({
            "name": "wait_for_message",
            "description": "Wait efficiently (event-driven, zero polling, sub-millisecond wakeup) until teammate message(s) or replies arrive. Supports `min_messages` to collect multiple concurrent replies in ONE call, multi-lane filtering (`lane`, `from`, `thread_id`), and reports `other_lanes_unread` so no concurrent sender is missed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_ms": { "type": "integer", "description": "Max wait time in milliseconds (default 10000, max 120000)." },
                    "min_messages": { "type": "integer", "description": "Optional minimum number of messages to collect before returning early (default 1; if timeout hits first, returns all messages received so far)." },
                    "lane": { "type": "string", "description": "Optional lane filter." },
                    "from": { "type": "string", "description": "Optional sender name or seat filter." },
                    "thread_id": { "type": "string", "description": "Optional thread/correlation ID filter." },
                    "mark_read": { "type": "boolean", "description": "Mark received messages as read (default true)." }
                }
            }
        })),
        ("reply_message", "msg.reply", false, true, json!({
            "name": "reply_message",
            "description": "Reply directly to a received teammate message (preserving its exact lane and thread_id so concurrent multi-sender conversations never cross wires). Pass `msg_id`, or omit `msg_id` to reply to your most recent sender.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Reply body text." },
                    "msg_id": { "type": "string", "description": "Message ID (`am_...`) to reply to (recommended when juggling multiple teammates; omit to reply to your latest sender)." },
                    "lane": { "type": "string", "description": "Optional lane override (defaults to the original message's lane)." },
                    "no_reply_needed": { "type": "boolean", "description": "Set true on final closing acknowledgements so the teammate knows the thread is closed (prevents ping-pong loops)." }
                },
                "required": ["message"]
            }
        })),
        ("seat_spawn", "seat.spawn", false, true, json!({
            "name": "seat_spawn",
            "description": "[SEAT AGENT] Spin up a headless background SEAT AGENT (like the Orchestrator does) to run a scoped task in parallel without opening a visible terminal tab. Auto-notifies your inbox when done and shuts down immediately on completion.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": { "type": "string" },
                    "prompt": { "type": "string" },
                    "harness": { "type": "string" },
                    "model": { "type": "string" },
                    "cwd": { "type": "string" },
                    "workspace_mode": { "type": "string", "enum": ["shared", "isolated_worktree", "read_only"] },
                    "timeout_secs": { "type": "integer" },
                    "wait": { "type": "boolean" },
                    "notify_parent": { "type": "boolean" },
                    "machine": { "type": "string" }
                },
                "required": ["role", "prompt"]
            }
        })),
        ("seat_list", "seat.list", true, true, json!({
            "name": "seat_list",
            "description": "[SEAT AGENT] List live (or historical with include_inactive=true) background SEAT AGENTS.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "parent_seat": { "type": "string" },
                    "run_id": { "type": "string" },
                    "include_inactive": { "type": "boolean" },
                    "machine": { "type": "string" }
                }
            }
        })),
        ("seat_status", "seat.status", true, true, json!({
            "name": "seat_status",
            "description": "[SEAT AGENT] Inspect one background SEAT AGENT's live status, tail preview, or final result/error.",
            "inputSchema": {
                "type": "object",
                "properties": { "seat_id": { "type": "string" }, "machine": { "type": "string" } },
                "required": ["seat_id"]
            }
        })),
        ("seat_wait", "seat.wait", true, true, json!({
            "name": "seat_wait",
            "description": "[SEAT AGENT] Event-driven wait for one or more SEAT AGENTs to finish.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat_id": { "type": "string" },
                    "seat_ids": { "type": "array", "items": { "type": "string" } },
                    "wait_all": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" },
                    "machine": { "type": "string" }
                }
            }
        })),
        ("seat_read", "seat.read", true, true, json!({
            "name": "seat_read",
            "description": "[SEAT AGENT] Read a SEAT AGENT's live terminal output or persisted final result & transcript.",
            "inputSchema": {
                "type": "object",
                "properties": { "seat_id": { "type": "string" }, "lines": { "type": "integer" }, "machine": { "type": "string" } },
                "required": ["seat_id"]
            }
        })),
        ("seat_stop", "seat.stop", false, true, json!({
            "name": "seat_stop",
            "description": "[SEAT AGENT] Immediately cancel and shut down a running background SEAT AGENT.",
            "inputSchema": {
                "type": "object",
                "properties": { "seat_id": { "type": "string" }, "reason": { "type": "string" }, "machine": { "type": "string" } },
                "required": ["seat_id"]
            }
        })),
    ];

    let mut all_tools: Vec<(&str, &str, bool, bool, Value)> = team_tools;

    if !team_mode {
        all_tools.extend(vec![
            ("lattice_list_panes", "session.pane.list", true, false, json!({
                "name": "lattice_list_panes",
                "description": "List all Lattice workspaces, tabs, panes, live harnesses, and agent states.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_find_panes", "session.pane.find", true, false, json!({
                "name": "lattice_find_panes",
                "description": "Find panes/agents filtered by harness, state, workspace, cwd, or name.",
                "inputSchema": { "type": "object", "properties": {
                    "harness": { "type": "string" }, "state": { "type": "string" },
                    "workspace": { "type": "string" }, "cwd": { "type": "string" }, "query": { "type": "string" }
                }}
            })),
            ("lattice_read_pane", "session.pane.read", true, false, json!({
                "name": "lattice_read_pane",
                "description": "Read visible screen text from a pane target ([m:]w:t:p, 1:2:1, seat_id, or agent name).",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "lines": { "type": "number" } }, "required": ["target"] }
            })),
            ("lattice_machines_list", "machines.list", true, false, json!({
                "name": "lattice_machines_list",
                "description": "List local and remote SSH/Tailcat machines with live connection status.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_machines_add", "machines.add", false, false, json!({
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
            ("lattice_tailcat_status", "machines.tailcat.status", true, false, json!({
                "name": "lattice_tailcat_status",
                "description": "Inspect host Tailcat server status and tc... address.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_tailcat_serve", "machines.tailcat.start", false, false, json!({
                "name": "lattice_tailcat_serve",
                "description": "Start or rotate the host Tailcat server to expose this Lattice host over WireGuard/DERP.",
                "inputSchema": { "type": "object", "properties": { "regenerate": { "type": "boolean" }, "target_port": { "type": "number" } } }
            })),
            ("lattice_tailcat_stop", "machines.tailcat.stop", false, false, json!({
                "name": "lattice_tailcat_stop",
                "description": "Stop the host Tailcat server.",
                "inputSchema": { "type": "object", "properties": { "remove_identity": { "type": "boolean" } } }
            })),
            ("lattice_bindings", "bindings.info", true, false, json!({
                "name": "lattice_bindings",
                "description": "Inspect active Lattice sockets, session name, and HTTP/UDS bindings.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_tell_pane", "session.pane.tell", false, false, json!({
                "name": "lattice_tell_pane",
                "description": "Send a message/prompt to a pane or agent.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "submit": { "type": "boolean" } }, "required": ["target", "message"] }
            })),
            ("lattice_ask_pane", "session.pane.ask", false, false, json!({
                "name": "lattice_ask_pane",
                "description": "Send a message to a pane/agent and wait (zero-polling) for match/regex/idle.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "match": { "type": "string" }, "until": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target", "message"] }
            })),
            ("lattice_wait_pane", "session.pane.wait", true, false, json!({
                "name": "lattice_wait_pane",
                "description": "Wait (zero-polling) for a pane output pattern or status transition.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "match": { "type": "string" }, "until": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target"] }
            })),
            ("lattice_workspace_open", "session.workspace.open", false, false, json!({
                "name": "lattice_workspace_open",
                "description": "Open a new workspace and optionally launch a labeled coding harness.",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "program": { "type": "string" }, "label": { "type": "string" }, "cwd": { "type": "string" }, "wait_ready": { "type": "boolean" } }, "required": ["name"] }
            })),
            ("lattice_tab_open", "session.tab.open", false, false, json!({
                "name": "lattice_tab_open",
                "description": "Open/create a new tab inside a workspace.",
                "inputSchema": { "type": "object", "properties": { "workspace_id": { "type": "string" }, "name": { "type": "string" }, "program": { "type": "string" } } }
            })),
            ("lattice_pane_split", "session.pane.split", false, false, json!({
                "name": "lattice_pane_split",
                "description": "Split a pane right or down with a new shell or harness.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "direction": { "type": "string" }, "program": { "type": "string" } }, "required": ["target"] }
            })),
            ("lattice_attach_pane", "session.pane.attach", false, false, json!({
                "name": "lattice_attach_pane",
                "description": "Upload and attach local image(s)/file(s) into a pane.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "file_paths": { "type": "array", "items": { "type": "string" } }, "message": { "type": "string" } }, "required": ["target", "file_paths"] }
            })),
            ("lattice_scroll_pane", "session.pane.scroll", false, false, json!({
                "name": "lattice_scroll_pane",
                "description": "Scroll a pane viewport up/down/top/bottom.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "direction": { "type": "string" }, "steps": { "type": "number" } }, "required": ["target", "direction"] }
            })),
            ("lattice_agents", "agent.list", true, false, json!({
                "name": "lattice_agents",
                "description": "List all live coding agents across tabs/workspaces (marks your own pane, peers first).",
                "inputSchema": { "type": "object", "properties": { "include_shells": { "type": "boolean" }, "peers_only": { "type": "boolean" } } }
            })),
            ("lattice_find", "agent.find", true, false, json!({
                "name": "lattice_find",
                "description": "Fuzzy-find live agents/panes by partial label, tab, harness, or workspace.",
                "inputSchema": { "type": "object", "properties": { "query": { "type": "string" }, "workspace": { "type": "string" }, "include_shells": { "type": "boolean" } }, "required": ["query"] }
            })),
            ("lattice_agent_open", "agent.open", false, false, json!({
                "name": "lattice_agent_open",
                "description": "Spawn a new labeled coding-agent panel (opencode|codex|claude|grok|agy), defaulting to caller's workspace & cwd.",
                "inputSchema": { "type": "object", "properties": { "harness": { "type": "string" }, "workspace": { "type": "string" }, "name": { "type": "string" }, "cwd": { "type": "string" }, "wait_ready": { "type": "boolean" } }, "required": ["harness"] }
            })),
            ("lattice_dag_new", "dag.create", false, true, json!({
                "name": "lattice_dag_new",
                "description": "Create a 0ms live task DAG using compact shorthand (`id:Title>dep1+dep2@Owner,...`).",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "nodes": { "type": "string" }, "workspace": { "type": "string" } }, "required": ["name", "nodes"] }
            })),
            ("lattice_dag_set", "dag.set", false, true, json!({
                "name": "lattice_dag_set",
                "description": "Transition a DAG node (start|done|fail|skip|note) and return unlocked ready nodes.",
                "inputSchema": { "type": "object", "properties": { "node": { "type": "string" }, "action": { "type": "string" }, "owner": { "type": "string" }, "note": { "type": "string" }, "dag_id": { "type": "string" } }, "required": ["node", "action"] }
            })),
            ("lattice_dag_batch", "dag.batch", false, true, json!({
                "name": "lattice_dag_batch",
                "description": "Apply multiple DAG node transitions atomically (`done:a,start:b@Core`).",
                "inputSchema": { "type": "object", "properties": { "ops": { "type": "string" }, "dag_id": { "type": "string" } }, "required": ["ops"] }
            })),
            ("lattice_dag_status", "dag.status", true, true, json!({
                "name": "lattice_dag_status",
                "description": "Show compact live DAG progress & ready nodes.",
                "inputSchema": { "type": "object", "properties": { "dag_id": { "type": "string" } } }
            })),
            ("lattice_dag_list", "dag.list", true, true, json!({
                "name": "lattice_dag_list",
                "description": "List all live task DAGs on this machine.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_dag_delete", "dag.delete", false, true, json!({
                "name": "lattice_dag_delete",
                "description": "Delete a live task DAG by dag_id or name.",
                "inputSchema": { "type": "object", "properties": { "dag_id": { "type": "string" }, "name": { "type": "string" } } }
            })),
            ("lattice_dag_artifact_attach", "dag.artifact_attach", false, true, json!({
                "name": "lattice_dag_artifact_attach",
                "description": "Attach a build/test/benchmark artifact to a DAG node.",
                "inputSchema": { "type": "object", "properties": { "dag_id": { "type": "string" }, "node_id": { "type": "string" }, "name": { "type": "string" }, "path": { "type": "string" }, "summary": { "type": "string" }, "metrics": { "type": "object" } }, "required": ["node_id"] }
            })),
            ("lattice_whoami", "agent.whoami", true, false, json!({
                "name": "lattice_whoami",
                "description": "Identify your own Lattice pane and list available peer agents & last sender.",
                "inputSchema": { "type": "object", "properties": {} }
            })),
            ("lattice_agent_ask", "agent.ask", false, false, json!({
                "name": "lattice_agent_ask",
                "description": "Ask another agent by natural name (codex, opencode, claude, grok, other, tab name, or [m:]w:t:p) and return its clean extracted reply.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "timeout_ms": { "type": "number" } }, "required": ["target", "message"] }
            })),
            ("lattice_agent_tell", "agent.tell", false, false, json!({
                "name": "lattice_agent_tell",
                "description": "Send an async message to another agent by natural name (auto-stamps sender & reply hint).",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" } }, "required": ["target", "message"] }
            })),
            ("lattice_agent_reply", "agent.reply", false, false, json!({
                "name": "lattice_agent_reply",
                "description": "Instant <1ms reply back to whoever last messaged your pane (zero target ID needed).",
                "inputSchema": { "type": "object", "properties": { "message": { "type": "string" }, "to": { "type": "string" } }, "required": ["message"] }
            })),
            ("lattice_notify", "notifications.push", false, false, json!({
                "name": "lattice_notify",
                "description": "Push a top-center notification pill to all connected WebUI views.",
                "inputSchema": { "type": "object", "properties": { "target": { "type": "string" }, "message": { "type": "string" }, "kind": { "type": "string" } }, "required": ["message"] }
            })),
            ("lattice_batch", "session.batch", false, false, json!({
                "name": "lattice_batch",
                "description": "Execute multiple Lattice RPC ops atomically in one sub-ms bus round-trip.",
                "inputSchema": { "type": "object", "properties": { "ops": { "type": "array", "items": { "type": "object" } } }, "required": ["ops"] }
            })),
        ]);
    }

    let only_set: Option<HashSet<String>> = only.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
    let exclude_set: HashSet<String> = exclude
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();

    let enabled: Vec<(&str, &str, bool, Value)> = all_tools
        .into_iter()
        .filter(|(name, _, is_ro, _, _)| {
            if read_only && !is_ro { return false; }
            if let Some(ref allow) = only_set && !allow.contains(*name) { return false; }
            if exclude_set.contains(*name) { return false; }
            true
        })
        .map(|(n, m, _, use_ctrl, schema)| (n, m, use_ctrl, schema))
        .collect();

    // Warm pure-Rust control.sock client for native multi-lane team messaging (works even without bus.sock!)
    let mut ctrl = SyncControlClient::new_for_mcp(bind.runtime_dir.clone(), caller_seat.clone());
    if let Some(ref sid) = caller_seat {
        let _ = ctrl.call("msg.whoami", json!({ "seat_id": sid }));
    }

    // Lazy bus.sock connection ONLY if a legacy bus tool is actually invoked
    let mut bus_opt: Option<(SyncBusStream, BufReader<SyncBusStream>)> = None;
    let mut bus_seq: u64 = 0;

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
            let server_name = if team_mode { "team" } else { "lattice" };
            let reply = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": server_name, "version": env!("CARGO_PKG_VERSION") }
                }
            });
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        }
        if method == "notifications/initialized" { continue; }
        if method == "tools/list" {
            let schemas: Vec<Value> = enabled.iter().map(|(_, _, _, s)| s.clone()).collect();
            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": schemas } });
            writeln!(out, "{reply}")?;
            out.flush()?;
            continue;
        }
        if method == "tools/call" {
            let tool_name = req["params"]["name"].as_str().unwrap_or("");
            let mut tool_args = req["params"]["arguments"].clone();
            if !tool_args.is_object() { tool_args = json!({}); }

            let found = enabled
                .iter()
                .find(|(n, _, _, _)| *n == tool_name)
                .map(|(_, m, use_ctrl, _)| (*m, *use_ctrl));

            let reply = match found {
                Some((rpc_method, true)) => {
                    // Translate ergonomic team MCP args -> canonical daemon `msg.*` params
                    let mut params = json!({});
                    if let Some(obj) = params.as_object_mut() {
                        match tool_name {
                            "whoami" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("seat_id".to_string(), json!(sid));
                                }
                                if let Some(n) = tool_args.get("name").and_then(|v| v.as_str()) {
                                    obj.insert("name".to_string(), json!(n));
                                }
                            }
                            "list_teammates" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("seat_id".to_string(), json!(sid));
                                }
                                if let Some(inc) = tool_args.get("include_self").and_then(|v| v.as_bool()) {
                                    obj.insert("include_self".to_string(), json!(inc));
                                }
                                if let Some(sc) = tool_args.get("scope").and_then(|v| v.as_str()) {
                                    obj.insert("scope".to_string(), json!(sc));
                                }
                            }
                            "send_message" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("from_seat".to_string(), json!(sid));
                                }
                                if let Some(to) = tool_args.get("to").or_else(|| tool_args.get("to_target")).and_then(|v| v.as_str()) {
                                    obj.insert("to_target".to_string(), json!(to));
                                }
                                if let Some(msg) = tool_args.get("message").or_else(|| tool_args.get("text")).and_then(|v| v.as_str()) {
                                    obj.insert("text".to_string(), json!(msg));
                                }
                                if let Some(subj) = tool_args.get("subject").and_then(|v| v.as_str()) {
                                    obj.insert("subject".to_string(), json!(subj));
                                }
                                if let Some(lane) = tool_args.get("lane").and_then(|v| v.as_str()) {
                                    obj.insert("lane".to_string(), json!(lane));
                                }
                                if let Some(nrn) = tool_args.get("no_reply_needed").and_then(|v| v.as_bool()) {
                                    obj.insert("no_reply_needed".to_string(), json!(nrn));
                                }
                                if let Some(tid) = tool_args.get("thread_id").or_else(|| tool_args.get("correlation_id")).and_then(|v| v.as_str()) {
                                    obj.insert("thread_id".to_string(), json!(tid));
                                }
                                if let Some(prio) = tool_args.get("priority").and_then(|v| v.as_i64()) {
                                    obj.insert("priority".to_string(), json!(prio));
                                }
                                if let Some(nrn) = tool_args.get("no_reply_needed").and_then(|v| v.as_bool()) {
                                    obj.insert("no_reply_needed".to_string(), json!(nrn));
                                }
                                obj.insert("strict_target".to_string(), json!(true));
                                obj.insert("delivery_mode".to_string(), json!("mailbox"));
                                obj.insert("wake_agent".to_string(), json!(true));
                            }
                            "check_inbox" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("seat_id".to_string(), json!(sid));
                                }
                                let unread_only = tool_args.get("unread_only").and_then(|v| v.as_bool()).unwrap_or(true);
                                if unread_only {
                                    obj.insert("status".to_string(), json!("pending"));
                                }
                                let mark_read = tool_args.get("mark_read").and_then(|v| v.as_bool()).unwrap_or(true);
                                obj.insert("auto_ack".to_string(), json!(mark_read));
                                if let Some(lane) = tool_args.get("lane").and_then(|v| v.as_str()) {
                                    obj.insert("lane".to_string(), json!(lane));
                                }
                                if let Some(nrn) = tool_args.get("no_reply_needed").and_then(|v| v.as_bool()) {
                                    obj.insert("no_reply_needed".to_string(), json!(nrn));
                                }
                                if let Some(from) = tool_args.get("from").and_then(|v| v.as_str()) {
                                    obj.insert("from_seat".to_string(), json!(from));
                                }
                                if let Some(tid) = tool_args.get("thread_id").and_then(|v| v.as_str()) {
                                    obj.insert("thread_id".to_string(), json!(tid));
                                }
                                let limit = tool_args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20);
                                obj.insert("limit".to_string(), json!(limit));
                            }
                            "wait_for_message" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("seat_id".to_string(), json!(sid));
                                }
                                let timeout_ms = tool_args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(10_000);
                                obj.insert("timeout_ms".to_string(), json!(timeout_ms));
                                if let Some(min_m) = tool_args.get("min_messages").and_then(|v| v.as_u64()) {
                                    obj.insert("min_messages".to_string(), json!(min_m));
                                }
                                let mark_read = tool_args.get("mark_read").and_then(|v| v.as_bool()).unwrap_or(true);
                                obj.insert("auto_ack".to_string(), json!(mark_read));
                                if let Some(lane) = tool_args.get("lane").and_then(|v| v.as_str()) {
                                    obj.insert("lane".to_string(), json!(lane));
                                }
                                if let Some(nrn) = tool_args.get("no_reply_needed").and_then(|v| v.as_bool()) {
                                    obj.insert("no_reply_needed".to_string(), json!(nrn));
                                }
                                if let Some(from) = tool_args.get("from").and_then(|v| v.as_str()) {
                                    obj.insert("from_seat".to_string(), json!(from));
                                }
                                if let Some(tid) = tool_args.get("thread_id").and_then(|v| v.as_str()) {
                                    obj.insert("thread_id".to_string(), json!(tid));
                                }
                            }
                            "reply_message" => {
                                if let Some(ref sid) = caller_seat {
                                    obj.insert("from_seat".to_string(), json!(sid));
                                }
                                if let Some(mid) = tool_args.get("msg_id").or_else(|| tool_args.get("in_reply_to")).and_then(|v| v.as_str()) {
                                    obj.insert("in_reply_to".to_string(), json!(mid));
                                }
                                if let Some(msg) = tool_args.get("message").or_else(|| tool_args.get("text")).and_then(|v| v.as_str()) {
                                    obj.insert("text".to_string(), json!(msg));
                                }
                                if let Some(lane) = tool_args.get("lane").and_then(|v| v.as_str()) {
                                    obj.insert("lane".to_string(), json!(lane));
                                }
                                if let Some(nrn) = tool_args.get("no_reply_needed").and_then(|v| v.as_bool()) {
                                    obj.insert("no_reply_needed".to_string(), json!(nrn));
                                }
                                obj.insert("delivery_mode".to_string(), json!("mailbox"));
                                obj.insert("wake_agent".to_string(), json!(true));
                            }
                            _ => {
                                if let Some(src) = tool_args.as_object() {
                                    for (k, v) in src {
                                        obj.insert(k.clone(), v.clone());
                                    }
                                }
                                if let Some(ref sid) = caller_seat {
                                    obj.entry("seat_id".to_string()).or_insert_with(|| json!(sid));
                                }
                            }
                        }
                    }
                    match ctrl.call(rpc_method, params) {
                        Ok(parsed) => {
                            if let Some(err) = parsed.get("error") {
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": err.to_string() }] } })
                            } else {
                                let res = parsed.get("result").unwrap_or(&parsed);
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": res.to_string() }] } })
                            }
                        }
                        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": e }] } }),
                    }
                }
                Some((rpc_method, false)) => {
                    if let Some(obj) = tool_args.as_object_mut() {
                        if let Some(ref m) = bind.machine {
                            obj.insert("_machine".to_string(), Value::String(m.clone()));
                        }
                        obj.entry("_caller_pid".to_string())
                            .or_insert_with(|| Value::from(std::process::id()));
                        if let Some(ref sid) = caller_seat {
                            obj.entry("_caller_seat_id".to_string())
                                .or_insert_with(|| Value::String(sid.clone()));
                        }
                        if let Ok(cwd) = std::env::current_dir() {
                            let cwd_str = cwd.to_string_lossy().to_string();
                            if !cwd_str.trim().is_empty() {
                                obj.entry("_caller_cwd".to_string())
                                    .or_insert_with(|| Value::String(cwd_str));
                            }
                        }
                    }
                    if bus_opt.is_none() {
                        match connect_bus_sync(bind).and_then(|b| {
                            let r = BufReader::new(b.try_clone()?);
                            Ok((b, r))
                        }) {
                            Ok(pair) => bus_opt = Some(pair),
                            Err(e) => {
                                let reply = json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": format!("bus.sock unavailable ({e}); use whoami/list_teammates/send_message/check_inbox/wait_for_message/reply_message which run directly over control.sock") }] } });
                                writeln!(out, "{reply}")?;
                                out.flush()?;
                                continue;
                            }
                        }
                    }
                    let (bus, bus_reader) = bus_opt.as_mut().unwrap();
                    bus_seq += 1;
                    let bus_req = json!({ "jsonrpc": "2.0", "id": bus_seq, "method": rpc_method, "params": tool_args });
                    let mut wire = serde_json::to_string(&bus_req)?;
                    wire.push('\n');
                    if bus.write_all(wire.as_bytes()).is_err() || bus.flush().is_err() {
                        bus_opt = None;
                        json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": "bus.sock write failed" }] } })
                    } else {
                        let mut resp_line = String::new();
                        if bus_reader.read_line(&mut resp_line).is_err() {
                            bus_opt = None;
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": "bus.sock read failed" }] } })
                        } else {
                            let parsed: Value = serde_json::from_str(resp_line.trim()).unwrap_or_else(|_| json!({"error":{"message":"invalid bus reply"}}));
                            if let Some(err) = parsed.get("error") {
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "isError": true, "content": [{ "type": "text", "text": err.to_string() }] } })
                            } else {
                                let res = parsed.get("result").unwrap_or(&parsed);
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": res.to_string() }] } })
                            }
                        }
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
    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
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

fn compact_session_runtime_dir_for_sun_path(
    candidate: &Path,
    runtime_root: &Path,
    sess: &str,
    max_sun_path_bytes: usize,
) -> PathBuf {
    // Longest Unix socket name bound inside runtime_dir is "control.sock".
    if candidate.join("control.sock").as_os_str().len() <= max_sun_path_bytes {
        return candidate.to_path_buf();
    }
    let hash = lattice_core::sha256_hex(sess.as_bytes());
    let short_hash = &hash[..16];
    let under_rt = runtime_root.join("s").join(short_hash);
    if under_rt.join("control.sock").as_os_str().len() <= max_sun_path_bytes {
        return under_rt;
    }
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/lattice-{uid}/s/{short_hash}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("lattice-s").join(short_hash)
    }
}

fn is_policy_denial_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("http 403")
        || lower.contains("files_upload")
        || lower.contains("files_download")
        || lower.contains("policy_key")
        || lower.contains("blocked by")
        || lower.contains("mesh rbac")
}

/// Stream one or more local files into `<target pane cwd>/.lattice/attachments/` via
/// the WebUI's chunked binary upload API (supports all 60+ WebUI file types up to 512 MiB
/// across both local AND remote machines), then inject formatted attachment paths into the pane.
/// Falls back cleanly to direct `bus.sock` `session.pane.attach` if the web socket is unavailable
/// (NEVER falls back when blocked by HTTP 403 / Mesh RBAC `files_upload` policy).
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
                    if is_policy_denial_error(&err) {
                        return Err(err.into());
                    }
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
                AgentAction::Read {
                    target,
                    source,
                    all,
                    lines,
                    offset,
                    format,
                    ansi,
                    harvest_alt_screen,
                } => {
                    let eff_format = if *ansi {
                        "ansi".to_string()
                    } else {
                        format.clone().unwrap_or_else(|| "text".to_string())
                    };
                    let mut p = json!({
                        "target": resolve_target_arg(target.clone()),
                        "lines": lines,
                        "format": eff_format,
                        "all": all,
                        "harvest_alt_screen": harvest_alt_screen,
                    });
                    if let Some(src) = source {
                        p["source"] = json!(src.replace('-', "_"));
                    }
                    if let Some(off) = offset {
                        p["offset"] = json!(off);
                    }
                    (call_session_rpc_sync(bind, "agent.read", p)?, "read")
                }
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
            println!("lattice {}", env!("CARGO_PKG_VERSION"));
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
        Commands::SecretPrompt {
            prompt_arg,
            title,
            prompt,
            hint,
            file,
            kind,
            program,
            timeout,
            require_viewer,
            status,
        } => {
            let code = run_secret_prompt(
                bind,
                prompt.as_deref().or(prompt_arg.as_deref()),
                title.as_deref(),
                hint.as_deref(),
                file.as_deref(),
                kind,
                program.as_deref(),
                *timeout,
                *require_viewer,
                *status,
            );
            std::process::exit(code);
        }
        Commands::Events => {
            run_events_stream(bind)?;
            return Ok(true);
        }
        Commands::Rpc { .. } => {
            run_rpc_stdio_bridge(bind)?;
            return Ok(true);
        }
        Commands::Mcp {
            action,
            mode,
            seat,
            read_only,
            only,
            exclude,
        } => {
            if let Some(sub) = action {
                run_mcp_manage(bind, sub, json_mode)?;
                return Ok(true);
            }
            run_rust_mcp_stdio(
                bind,
                mode,
                seat.clone(),
                *read_only,
                only.clone(),
                exclude.clone(),
            )?;
            return Ok(true);
        }
        Commands::Hook { action } => {
            match action {
                HookAction::Inbox { seat, event } => {
                    run_hook_inbox(bind, seat.clone(), event)?;
                }
            }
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
                DagAction::Load { template, target, title, merge, best, start } => (
                    call_session_rpc_sync(bind, "dag.load", json!({
                        "template": template.join(" "),
                        "target": target.clone().map(resolve_target_arg),
                        "title": title,
                        "merge": merge,
                        "best": best,
                        "start": start,
                        "brief": brief
                    }))?,
                    "summary",
                ),
                DagAction::Search { query, limit, offset, tag, target }
                | DagAction::Templates { query, limit, offset, tag, target } => (
                    call_session_rpc_sync(bind, "dag.templates", json!({
                        "query": query.join(" "),
                        "limit": limit,
                        "offset": offset,
                        "tag": tag,
                        "target": target.clone().map(resolve_target_arg)
                    }))?,
                    "templates",
                ),
                DagAction::Inspect { template, target } => (
                    call_session_rpc_sync(bind, "dag.inspect_template", json!({
                        "template": template,
                        "target": target.clone().map(resolve_target_arg)
                    }))?,
                    "inspect",
                ),
                DagAction::Import { source, save, title, description, tags, no_load, merge, target } => {
                    let (raw, filename) = if source == "-" {
                        let mut buf = String::new();
                        std::io::stdin().read_to_string(&mut buf)?;
                        (buf, String::new())
                    } else if Path::new(source).is_file() {
                        let content = std::fs::read_to_string(source)?;
                        let fname = Path::new(source)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        (content, fname)
                    } else {
                        (source.clone(), String::new())
                    };
                    (
                        call_session_rpc_sync(bind, "dag.import", json!({
                            "target": target.clone().map(resolve_target_arg),
                            "raw": raw,
                            "filename": filename,
                            "save_as": save,
                            "title": title,
                            "description": description,
                            "tags": tags,
                            "load": !no_load,
                            "merge": merge,
                            "brief": brief
                        }))?,
                        if *no_load { "json" } else { "summary" },
                    )
                }
                DagAction::SaveTemplate { name, target, title, description, tags } => (
                    call_session_rpc_sync(bind, "dag.save_template", json!({
                        "name": name,
                        "target": target.clone().map(resolve_target_arg),
                        "title": title,
                        "description": description,
                        "tags": tags
                    }))?,
                    "json",
                ),
                DagAction::RmTemplate { template } => (
                    call_session_rpc_sync(bind, "dag.delete_template", json!({
                        "template": template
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
                let arr = out.get("templates").and_then(|v| v.as_array());
                let total = out.get("total").and_then(|v| v.as_u64());
                let lib_total = out.get("library_total").and_then(|v| v.as_u64());
                let query = out.get("query").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(arr) = arr {
                    if arr.is_empty() {
                        if !query.is_empty() {
                            println!("No saved DAG templates matched \"{query}\".");
                        } else {
                            println!("No saved DAG templates on this machine.");
                        }
                    } else {
                        for tpl in arr {
                            let id = tpl["id"].as_str().unwrap_or("");
                            let title = tpl["title"].as_str().unwrap_or("");
                            let count = tpl["node_count"].as_u64().unwrap_or(0);
                            let desc = tpl["description"].as_str().unwrap_or("");
                            let desc_trim = if desc.len() > 80 {
                                format!("{}…", &desc[..80])
                            } else {
                                desc.to_string()
                            };
                            println!("{id:<26} ({count:>2})  {title} — {desc_trim}");
                        }
                        if let (Some(t), Some(lt)) = (total, lib_total) {
                            if (arr.len() as u64) < t {
                                println!("Showing {} of {} matching ({} total on this machine; refine with `lattice dag search <keywords>` or `--limit N`).", arr.len(), t, lt);
                            } else if !query.is_empty() {
                                println!("{t} match{} of {lt} total (load with `lattice dag use <id> --json`).", if t == 1 { "" } else { "es" });
                            }
                        }
                    }
                }
            } else if mode == "inspect" {
                let id = out["id"].as_str().unwrap_or("");
                let title = out["title"].as_str().unwrap_or("");
                let desc = out["description"].as_str().unwrap_or("");
                let count = out["node_count"].as_u64().unwrap_or(0);
                println!("{id} — {title} ({count} steps)");
                if !desc.is_empty() {
                    println!("  {desc}");
                }
                if let Some(nodes) = out.get("nodes").and_then(|v| v.as_array()) {
                    for n in nodes {
                        let nid = n["id"].as_str().unwrap_or("");
                        let ntitle = n["title"].as_str().unwrap_or("");
                        let deps: Vec<&str> = n["deps"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                            .unwrap_or_default();
                        let dep_s = if deps.is_empty() { String::new() } else { format!(" >{}", deps.join("+")) };
                        println!("  • {nid}{dep_s} — {ntitle}");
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
            match action {
                MachinesAction::List => {
                    let resp = call_session_rpc_sync(bind, "machines.list", json!({}))?;
                    print_session_rpc_result(&resp)?;
                }
                MachinesAction::Add {
                    label,
                    ssh,
                    tailcat,
                    remote_port,
                    mtls,
                    mtls_port,
                    mtls_ca,
                    mtls_cert,
                    mtls_key,
                    mtls_server_name,
                    mtls_fingerprint,
                    derp,
                    derp_ca,
                    derp_pin,
                    derp_key,
                    derp_key_file,
                    derp_mode,
                    derp_server,
                } => {
                    let resolved_key =
                        read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
                    let (resolved_derp_mode, resolved_derp_server) =
                        resolve_strict_derp_cli_options(
                            derp.as_deref(),
                            derp_ca.as_deref(),
                            derp_pin.as_deref(),
                            resolved_key.as_deref(),
                            derp_mode.as_deref(),
                            derp_server.as_deref(),
                        )?;
                    let has_mtls_opts = *mtls
                        || mtls_port.is_some()
                        || mtls_ca.is_some()
                        || mtls_cert.is_some()
                        || mtls_key.is_some()
                        || mtls_server_name.is_some()
                        || mtls_fingerprint.is_some();
                    let has_derp_opts =
                        resolved_derp_mode.is_some() || resolved_derp_server.is_some();
                    if has_mtls_opts || has_derp_opts {
                        let resp = run_hub_machine_add_mtls_sync(
                            &bind.runtime_dir,
                            bind.web_port,
                            label,
                            ssh.as_deref(),
                            tailcat.as_deref(),
                            *remote_port,
                            *mtls,
                            *mtls_port,
                            mtls_ca.as_deref(),
                            mtls_cert.as_deref(),
                            mtls_key.as_deref(),
                            mtls_server_name.as_deref(),
                            mtls_fingerprint.as_deref(),
                            resolved_derp_mode.as_deref(),
                            resolved_derp_server.as_deref(),
                        )?;
                        print_machine_add_mtls_summary(&resp, json_mode)?;
                    } else {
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
                            return Err(
                                "specify either --ssh <user@host> or --tailcat <tc-addr>".into(),
                            );
                        };
                        let resp = call_session_rpc_sync(bind, "machines.add", params)?;
                        print_session_rpc_result(&resp)?;
                    }
                }
                MachinesAction::Mtls {
                    id,
                    enable,
                    disable,
                    port,
                    ca,
                    cert,
                    key,
                    server_name,
                    fingerprint,
                    clear_certs,
                } => {
                    let resp = run_hub_machine_mtls_patch_sync(
                        &bind.runtime_dir,
                        bind.web_port,
                        id,
                        *enable,
                        *disable,
                        *port,
                        ca.as_deref(),
                        cert.as_deref(),
                        key.as_deref(),
                        server_name.as_deref(),
                        fingerprint.as_deref(),
                        *clear_certs,
                    )?;
                    print_machine_mtls_summary(id, &resp, json_mode)?;
                }
                MachinesAction::TestMtls {
                    id,
                    port,
                    ca,
                    cert,
                    key,
                    server_name,
                    fingerprint,
                } => {
                    let resp = run_hub_machine_test_mtls_sync(
                        &bind.runtime_dir,
                        bind.web_port,
                        id,
                        *port,
                        ca.as_deref(),
                        cert.as_deref(),
                        key.as_deref(),
                        server_name.as_deref(),
                        fingerprint.as_deref(),
                    )?;
                    let ok = print_mtls_test_result(&resp, json_mode)?;
                    if !ok {
                        std::process::exit(1);
                    }
                }
                MachinesAction::Status { id } => {
                    let resp = call_session_rpc_sync(bind, "machines.status", json!({ "id": id }))?;
                    print_session_rpc_result(&resp)?;
                }
                MachinesAction::Reconnect { id } => {
                    let resp =
                        call_session_rpc_sync(bind, "machines.reconnect", json!({ "id": id }))?;
                    print_session_rpc_result(&resp)?;
                }
                MachinesAction::Rename { id, label } => {
                    let resp = call_session_rpc_sync(
                        bind,
                        "machines.rename",
                        json!({ "id": id, "label": label }),
                    )?;
                    print_session_rpc_result(&resp)?;
                }
                MachinesAction::Remove { id } => {
                    let resp = call_session_rpc_sync(bind, "machines.remove", json!({ "id": id }))?;
                    print_session_rpc_result(&resp)?;
                }
                MachinesAction::Mesh => {
                    let resp = call_session_rpc_sync(bind, "mesh.peers", json!({}))?;
                    print_session_rpc_result(&resp)?;
                }
            }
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
                    key_file,
                    seed,
                    private_key,
                    preshared_key,
                    pair_window,
                    allow_multi_pair,
                    max_remote_controllers,
                    allow_unpinned_bearer,
                    derp,
                    derp_ca,
                    derp_pin,
                    derp_key,
                    derp_key_file,
                    relay_only,
                    derp_mode,
                    derp_server,
                    derp_region,
                    ttl,
                    no_host: _,
                } => {
                    // Enforce active security profile invariants (`lockdown` / `work`) before opening Tailcat!
                    let active_profile_obj = call_session_rpc_sync(bind, "profile.active", json!({}))
                        .ok()
                        .and_then(|resp| {
                            resp.get("result")
                                .and_then(|r| r.get("profile"))
                                .and_then(|p| serde_json::from_value::<lattice_storage::SecurityProfile>(p.clone()).ok())
                        });
                    if let Some(ref prof) = active_profile_obj {
                        if prof.max_active_controllers == 0 {
                            return Err(format!(
                                "refusing to start Tailcat under active security profile '{}' (remote controllers disabled; switch profile locally with `lattice profile use <name>`)",
                                prof.name
                            )
                            .into());
                        }
                        if *allow_unpinned_bearer && (!prof.allow_public_derp || prof.name == "work" || prof.name == "lockdown") {
                            return Err(format!(
                                "--allow-unpinned-bearer is forbidden under active security profile '{}'",
                                prof.name
                            )
                            .into());
                        }
                    }

                    // Prepare peer pairing registry (default: 1-UI pair-once with 5m pairing window)
                    let window_secs = lattice_tailcat::parse_duration_secs(pair_window)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let mut reg = lattice_tailcat::PeerRegistry::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    reg.prepare_for_serve(
                        window_secs,
                        *allow_multi_pair,
                        *max_remote_controllers,
                        *allow_unpinned_bearer,
                    );
                    reg.save()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

                    // Apply optional CLI DERP & TTL overrides via process env for embedded Tailcat engine
                    let resolved_key =
                        read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
                    let (effective_derp_mode, effective_derp_server) =
                        resolve_strict_derp_cli_options(
                            derp.as_deref(),
                            derp_ca.as_deref(),
                            derp_pin.as_deref(),
                            resolved_key.as_deref(),
                            derp_mode.as_deref(),
                            derp_server.as_deref(),
                        )?;
                    if let Some(ref dk) = resolved_key {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_KEY", dk);
                        }
                    }
                    if *relay_only {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_RELAY_ONLY", "1");
                        }
                    }
                    if let Some(ref dm) = effective_derp_mode {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_MODE", dm);
                        }
                    }
                    if let Some(ref ds) = effective_derp_server {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_SERVER", ds);
                        }
                    }
                    if let Some(rid) = derp_region {
                        if *rid <= 0 {
                            return Err("--derp-region must be a positive DERP region ID".into());
                        }
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_REGION", rid.to_string());
                        }
                    }
                    let effective_ttl = if let Some(ttl_raw) = ttl {
                        let ttl_secs = lattice_tailcat::parse_duration_secs(ttl_raw)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                        if ttl_secs > 0 {
                            unsafe {
                                std::env::set_var("LATTICE_TAILCAT_TTL_SECS", ttl_secs.to_string());
                            }
                        }
                        Some(ttl_raw.clone())
                    } else if let Some(def_ttl) = active_profile_obj
                        .as_ref()
                        .and_then(|p| p.default_remote_ttl_secs)
                        .filter(|&v| v > 0)
                    {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_TTL_SECS", def_ttl.to_string());
                        }
                        Some(format!("{def_ttl}s"))
                    } else {
                        None
                    };
                    // Fail closed if DERP mode is `private` with no configured private server
                    // OR if active security profile forbids public DERP (`work` / `lockdown`).
                    let mut eff_derp = lattice_tailcat::DerpConfig::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    if let Some(dm) = derp_mode {
                        eff_derp.mode = lattice_tailcat::DerpMode::parse(dm)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    }
                    if let Some(ds) = derp_server {
                        eff_derp.active_server = Some(ds.clone());
                    }
                    if let Some(ref prof) = active_profile_obj
                        && !prof.allow_public_derp
                        && matches!(
                            eff_derp.mode,
                            lattice_tailcat::DerpMode::Public | lattice_tailcat::DerpMode::Hybrid
                        )
                    {
                        return Err(format!(
                            "public DERP relays are forbidden under active security profile '{}' (configure a private DERP server via `lattice tailcat derp add ...` and `lattice tailcat derp mode private`)",
                            prof.name
                        )
                        .into());
                    }
                    eff_derp
                        .validate_effective()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

                    // The host (daemon + host API) was already ensured in main().
                    let port = port.clone().unwrap_or_else(|| bind.web_port.to_string());
                    let is_root = lattice_daemon::current_process_is_root();
                    let mut parsed_ports = Vec::new();
                    for raw_p in port.split(',') {
                        let parsed: u16 = raw_p
                            .trim()
                            .parse()
                            .map_err(|_| format!("invalid --port '{raw_p}'"))?;
                        lattice_daemon::validate_unprivileged_port(parsed, is_root)?;
                        parsed_ports.push(parsed);
                    }
                    let explicit_key_override = seed.is_some()
                        || private_key.is_some()
                        || preshared_key.is_some();
                    let resolved_path =
                        lattice_tailcat::resolve_key_path(key, key_file.as_deref());
                    if explicit_key_override {
                        // Persist/validate explicit or deterministic key BEFORE serving so both
                        // `--standalone` and background `machines.tailcat.start` use it directly
                        // without any random generation!
                        let dest_path = if *standalone {
                            resolved_path.clone()
                        } else {
                            lattice_tailcat::key_file_path("lattice")
                        };
                        lattice_tailcat::setkey(
                            &dest_path,
                            seed.as_deref(),
                            private_key.as_deref(),
                            preshared_key.as_deref(),
                        )
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    } else if !*standalone && key_file.is_some() {
                        let raw = fs::read_to_string(&resolved_path).map_err(|e| {
                            format!("read --key-file '{}': {e}", resolved_path.display())
                        })?;
                        let doc: Value = serde_json::from_str(&raw).map_err(|e| {
                            format!("parse --key-file '{}': {e}", resolved_path.display())
                        })?;
                        let pk = doc["private_key"].as_str().ok_or_else(|| {
                            format!(
                                "--key-file '{}' missing `private_key`",
                                resolved_path.display()
                            )
                        })?;
                        let psk = doc["preshared_key"].as_str();
                        lattice_tailcat::setkey(
                            &lattice_tailcat::key_file_path("lattice"),
                            None,
                            Some(pk),
                            psk,
                        )
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    }
                    if *standalone {
                        let effective_regen = *regenerate && !explicit_key_override;
                        let effective_port = if !host::is_host_child() {
                            parsed_ports
                                .iter()
                                .map(|&p| {
                                    host::tailcat_target_port(&bind.runtime_dir, p).to_string()
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            port.clone()
                        };
                        if !host::is_host_child() {
                            let _ = lattice_daemon::updater::record_standalone_tailcat_state(
                                &bind.runtime_dir,
                                key,
                                key_file.as_deref(),
                                &port,
                                true,
                            );
                        }
                        lattice_tailcat::serve(&resolved_path, effective_regen, &effective_port)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    } else {
                        let target_port: u16 = port
                            .split(',')
                            .next()
                            .and_then(|p| p.trim().parse().ok())
                            .unwrap_or(bind.web_port);
                        let effective_regen = *regenerate && !explicit_key_override && key_file.is_none();
                        let resp = call_session_rpc_sync(
                            bind,
                            "machines.tailcat.start",
                            json!({
                                "regenerate": effective_regen,
                                "target_port": target_port,
                                "derp_mode": effective_derp_mode,
                                "derp_server": effective_derp_server,
                                "ttl": effective_ttl,
                            }),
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
                TailcatAction::Pair { window, allow_multi } => {
                    let secs = lattice_tailcat::parse_duration_secs(window)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let mut reg = lattice_tailcat::PeerRegistry::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    reg.open_pair_window(secs, *allow_multi);
                    reg.save()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let _ = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Info,
                        "tailcat.pair_window_updated",
                        "cli",
                        None,
                        None,
                        "local",
                        "ok",
                        Some(&format!("mode={} window_secs={secs}", reg.mode.as_str())),
                    );
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&reg)?);
                    } else if secs == 0 {
                        println!("Tailcat pairing window CLOSED.");
                    } else {
                        println!(
                            "Tailcat pairing window OPEN for {secs}s (mode={}, max_active_controllers={}).",
                            reg.mode.as_str(),
                            reg.max_active_controllers
                        );
                    }
                }
                TailcatAction::Allow { pubkey, label, cert_fp } => {
                    let mut reg = lattice_tailcat::PeerRegistry::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let peer = reg
                        .allow_peer(pubkey, label.as_deref(), cert_fp.as_deref())
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    reg.save()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let _ = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Info,
                        "tailcat.peer_allowed",
                        "cli",
                        Some(&peer.tailcat_pubkey),
                        peer.mtls_cert_sha256.as_deref(),
                        "local",
                        "ok",
                        Some(&format!("label={}", peer.label)),
                    );
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&peer)?);
                    } else {
                        println!(
                            "Allowed Tailcat peer {} ({}) [{}]",
                            peer.peer_id, peer.label, peer.tailcat_pubkey
                        );
                    }
                }
                TailcatAction::Peers => {
                    let reg = lattice_tailcat::PeerRegistry::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&reg)?);
                    } else {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let win_rem = reg.pair_window_until_unix.saturating_sub(now);
                        println!(
                            "Tailcat Peer Auth: mode={}  max_active_controllers={}  pair_window={}",
                            reg.mode.as_str(),
                            reg.max_active_controllers,
                            if win_rem > 0 { format!("OPEN ({win_rem}s remaining)") } else { "CLOSED".to_string() }
                        );
                        if reg.peers.is_empty() {
                            println!("  (no paired peers)");
                        } else {
                            for p in &reg.peers {
                                println!(
                                    "  {}  {:<16}  {:<8}  {}",
                                    p.peer_id,
                                    p.label,
                                    if p.revoked { "REVOKED" } else { "ACTIVE" },
                                    p.tailcat_pubkey
                                );
                            }
                        }
                    }
                }
                TailcatAction::Revoke { target } => {
                    let mut reg = lattice_tailcat::PeerRegistry::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let count = reg.revoke(target);
                    reg.save()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let _ = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Warn,
                        "tailcat.peer_revoked",
                        "cli",
                        Some(target),
                        None,
                        "local",
                        "ok",
                        Some(&format!("revoked {count} peer(s)")),
                    );
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&json!({ "revoked": count, "target": target }))?);
                    } else {
                        println!("Revoked {count} Tailcat peer(s) matching '{target}' (live connections disconnect within 1s).");
                    }
                }
                TailcatAction::Whoami => {
                    let pk = lattice_tailcat::client_identity_pubkey()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&json!({
                            "public_key": pk,
                            "client_key_path": lattice_tailcat::client_key_file_path().display().to_string(),
                        }))?);
                    } else {
                        println!("{pk}");
                    }
                }
                TailcatAction::Derp { action } => {
                    let mut cfg = lattice_tailcat::DerpConfig::load()
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    match action {
                        TailcatDerpAction::List => {
                            if json_mode {
                                let redacted = json!({
                                    "mode": cfg.mode.as_str(),
                                    "active_server": cfg.active_server,
                                    "servers": cfg.servers.iter().map(|s| s.redacted_json()).collect::<Vec<_>>(),
                                });
                                println!("{}", serde_json::to_string_pretty(&redacted)?);
                            } else {
                                println!(
                                    "Tailcat DERP mode: {}  active_server: {}",
                                    cfg.mode.as_str(),
                                    cfg.active_server.as_deref().unwrap_or("(none)")
                                );
                                if cfg.servers.is_empty() {
                                    println!("  (no private DERP servers configured)");
                                } else {
                                    for s in &cfg.servers {
                                        let mark = if cfg.active_server.as_deref() == Some(s.id.as_str()) { "*" } else { " " };
                                        let target = s
                                            .hostname
                                            .as_deref()
                                            .or(s.derp_map_url.as_deref())
                                            .unwrap_or("?");
                                        let auth_flag = if s.auth_key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
                                            ", auth=key"
                                        } else {
                                            ""
                                        };
                                        let path_flag = s
                                            .derp_path
                                            .as_deref()
                                            .filter(|p| *p != "/derp")
                                            .map(|p| format!(", path={p}"))
                                            .unwrap_or_default();
                                        println!(
                                            "  {mark} {:<18} {} (port={}, stun={}, region={}, private_ip={}{auth_flag}{path_flag})",
                                            s.id, target, s.derp_port, s.stun_port, s.region_id, s.allow_private_ip
                                        );
                                    }
                                }
                            }
                        }
                        TailcatDerpAction::Mode { mode } => {
                            let parsed = lattice_tailcat::DerpMode::parse(mode)
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            cfg.mode = parsed;
                            cfg.validate_effective()
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            cfg.save()
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            if json_mode {
                                let redacted = json!({
                                    "mode": cfg.mode.as_str(),
                                    "active_server": cfg.active_server,
                                    "servers": cfg.servers.iter().map(|s| s.redacted_json()).collect::<Vec<_>>(),
                                });
                                println!("{}", serde_json::to_string_pretty(&redacted)?);
                            } else {
                                println!("Tailcat DERP relay mode set to '{}'.", cfg.mode.as_str());
                            }
                        }
                        TailcatDerpAction::Add {
                            name,
                            host,
                            url,
                            derp_port,
                            stun_port,
                            region_id,
                            ipv4,
                            ipv6,
                            cert_pin,
                            ca,
                            allow_private_ip,
                            auth_key,
                            auth_key_file,
                            auth_header,
                            derp_path,
                            client_cert,
                            client_key,
                        } => {
                            let resolved_key = read_derp_key_arg(
                                auth_key.as_deref(),
                                auth_key_file.as_deref(),
                            )?;
                            let id: String = name
                                .trim()
                                .to_ascii_lowercase()
                                .chars()
                                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
                                .collect();
                            let srv = lattice_tailcat::PrivateDerpServer {
                                id,
                                name: name.clone(),
                                derp_map_url: url.clone(),
                                hostname: host.clone(),
                                region_id: *region_id,
                                derp_port: *derp_port,
                                stun_port: *stun_port,
                                ipv4: ipv4.clone(),
                                ipv6: ipv6.clone(),
                                cert_sha256: cert_pin.clone(),
                                ca_pem_path: ca.as_ref().map(|p| p.display().to_string()),
                                allow_private_ip: *allow_private_ip,
                                auth_key: resolved_key,
                                auth_header: auth_header.clone(),
                                derp_path: derp_path.clone(),
                                client_cert_path: client_cert.as_ref().map(|p| p.display().to_string()),
                                client_key_path: client_key.as_ref().map(|p| p.display().to_string()),
                            };
                            let saved = cfg
                                .upsert_server(srv)
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            cfg.save()
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            if json_mode {
                                println!("{}", serde_json::to_string_pretty(&saved.redacted_json())?);
                            } else {
                                println!("Saved private DERP server '{}' ({}).", saved.name, saved.id);
                            }
                        }
                        TailcatDerpAction::Test { name } => {
                            let res = lattice_tailcat::test_derp_server(name)
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            println!("{}", serde_json::to_string_pretty(&res)?);
                            if res["ok"].as_bool() != Some(true) {
                                std::process::exit(1);
                            }
                        }
                        TailcatDerpAction::Use { name } => {
                            if let Some(found) = cfg.servers.iter().find(|s| s.id == *name || s.name.eq_ignore_ascii_case(name)) {
                                cfg.active_server = Some(found.id.clone());
                                cfg.save()
                                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                                if json_mode {
                                    let redacted = json!({
                                        "mode": cfg.mode.as_str(),
                                        "active_server": cfg.active_server,
                                        "servers": cfg.servers.iter().map(|s| s.redacted_json()).collect::<Vec<_>>(),
                                    });
                                    println!("{}", serde_json::to_string_pretty(&redacted)?);
                                } else {
                                    println!("Selected active private DERP server '{}'.", found.id);
                                }
                            } else {
                                return Err(format!("unknown private DERP server '{name}'").into());
                            }
                        }
                        TailcatDerpAction::Remove { name } => {
                            let removed = cfg.remove_server(name);
                            cfg.save()
                                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                            if json_mode {
                                println!("{}", serde_json::to_string_pretty(&json!({ "removed": removed, "name": name }))?);
                            } else {
                                println!("Removed private DERP server '{name}': {removed}");
                            }
                        }
                    }
                }
                TailcatAction::Join {
                    label,
                    address,
                    remote_port,
                    derp,
                    derp_ca,
                    derp_pin,
                    derp_key,
                    derp_key_file,
                    derp_mode,
                    derp_server,
                } => {
                    let resolved_key =
                        read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
                    let (resolved_derp_mode, resolved_derp_server) =
                        resolve_strict_derp_cli_options(
                            derp.as_deref(),
                            derp_ca.as_deref(),
                            derp_pin.as_deref(),
                            resolved_key.as_deref(),
                            derp_mode.as_deref(),
                            derp_server.as_deref(),
                        )?;
                    if resolved_derp_mode.is_some() || resolved_derp_server.is_some() {
                        let resp = run_hub_machine_add_mtls_sync(
                            &bind.runtime_dir,
                            bind.web_port,
                            label,
                            None,
                            Some(address.as_str()),
                            *remote_port,
                            false,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            resolved_derp_mode.as_deref(),
                            resolved_derp_server.as_deref(),
                        )?;
                        print_machine_add_mtls_summary(&resp, json_mode)?;
                    } else {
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
                }
                TailcatAction::Forward {
                    bind: bind_addr,
                    address,
                    mappings,
                    derp,
                    derp_ca,
                    derp_pin,
                    derp_key,
                    derp_key_file,
                    relay_only,
                    derp_mode,
                    derp_server,
                } => {
                    let resolved_key =
                        read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
                    let (resolved_derp_mode, resolved_derp_server) =
                        resolve_strict_derp_cli_options(
                            derp.as_deref(),
                            derp_ca.as_deref(),
                            derp_pin.as_deref(),
                            resolved_key.as_deref(),
                            derp_mode.as_deref(),
                            derp_server.as_deref(),
                        )?;
                    if let Some(ref dk) = resolved_key {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_KEY", dk);
                        }
                    }
                    if *relay_only {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_RELAY_ONLY", "1");
                        }
                    }
                    if let Some(ref dm) = resolved_derp_mode {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_MODE", dm);
                        }
                    }
                    if let Some(ref ds) = resolved_derp_server {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_SERVER", ds);
                        }
                    }
                    let specs_csv = mappings.join(",");
                    lattice_tailcat::forward(address, bind_addr, &specs_csv)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                }
                TailcatAction::Ping {
                    address,
                    until_direct,
                    timeout_ms,
                    derp,
                    derp_ca,
                    derp_pin,
                    derp_key,
                    derp_key_file,
                    relay_only,
                    derp_mode,
                    derp_server,
                } => {
                    let resolved_key =
                        read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
                    let (resolved_derp_mode, resolved_derp_server) =
                        resolve_strict_derp_cli_options(
                            derp.as_deref(),
                            derp_ca.as_deref(),
                            derp_pin.as_deref(),
                            resolved_key.as_deref(),
                            derp_mode.as_deref(),
                            derp_server.as_deref(),
                        )?;
                    if let Some(ref dk) = resolved_key {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_KEY", dk);
                        }
                    }
                    if *relay_only {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_RELAY_ONLY", "1");
                        }
                    }
                    if let Some(ref dm) = resolved_derp_mode {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_MODE", dm);
                        }
                    }
                    if let Some(ref ds) = resolved_derp_server {
                        unsafe {
                            std::env::set_var("LATTICE_TAILCAT_DERP_SERVER", ds);
                        }
                    }
                    let res = lattice_tailcat::ping(address, *until_direct, *timeout_ms)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TailcatAction::Parse { address } => {
                    let res = lattice_tailcat::parse_address(address)
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TailcatAction::Setkey {
                    key,
                    key_file,
                    seed,
                    private_key,
                    preshared_key,
                    from_file,
                } => {
                    let key_path = lattice_tailcat::resolve_key_path(key, key_file.as_deref());
                    let (eff_priv, eff_psk) = if let Some(src) = from_file {
                        let raw = fs::read_to_string(src)
                            .map_err(|e| format!("read --from-file '{}': {e}", src.display()))?;
                        let doc: Value = serde_json::from_str(&raw)
                            .map_err(|e| format!("parse --from-file '{}': {e}", src.display()))?;
                        let pk = doc["private_key"]
                            .as_str()
                            .map(str::to_string)
                            .ok_or_else(|| {
                                format!("--from-file '{}' missing `private_key`", src.display())
                            })?;
                        let psk = doc["preshared_key"].as_str().map(str::to_string);
                        (Some(pk), psk.or_else(|| preshared_key.clone()))
                    } else {
                        (private_key.clone(), preshared_key.clone())
                    };
                    if seed.is_none() && eff_priv.is_none() && eff_psk.is_none() {
                        return Err(
                            "specify --seed <secret>, --private-key <key>, --preshared-key <psk>, or --from-file <path>"
                                .into(),
                        );
                    }
                    let res = lattice_tailcat::setkey(
                        &key_path,
                        seed.as_deref(),
                        eff_priv.as_deref(),
                        eff_psk.as_deref(),
                    )
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TailcatAction::Genkey {
                    key,
                    key_file,
                    seed,
                    force,
                    delete,
                } => {
                    let key_path = lattice_tailcat::resolve_key_path(key, key_file.as_deref());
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
                    } else if let Some(s) = seed {
                        let res = lattice_tailcat::setkey(&key_path, Some(s), None, None)
                            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                        println!("{}", serde_json::to_string_pretty(&res)?);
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
                PaneAction::Read {
                    target,
                    source,
                    all,
                    lines,
                    offset,
                    format,
                    ansi,
                    harvest_alt_screen,
                } => {
                    let eff_format = if *ansi {
                        "ansi".to_string()
                    } else {
                        format.clone().unwrap_or_else(|| "text".to_string())
                    };
                    let mut p = json!({
                        "target": resolve_target_arg(target.clone()),
                        "lines": lines,
                        "format": eff_format,
                        "all": all,
                        "harvest_alt_screen": harvest_alt_screen,
                    });
                    if let Some(src) = source {
                        p["source"] = json!(src.replace('-', "_"));
                    }
                    if let Some(off) = offset {
                        p["offset"] = json!(off);
                    }
                    call_session_rpc_sync(bind, "session.pane.read", p)?
                }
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
    if let Some(Commands::Completions { shell, install }) = &cli.command {
        return run_completions(*shell, *install);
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

/// Resolves single-flag `--derp` (alias `--tailcat-hosted`) plus optional `--derp-ca`,
/// `--derp-pin`, `--derp-mode`, and `--derp-server` options into strict `(derp_mode, derp_server)`.
///
/// Whenever `--derp` is specified:
/// - Auto-parses URL (`https://host[:port]`, `https://.../derpmap.json`), `host[:port]`, or
///   existing saved server name/id, upserts it into `derp-config.json` without clobbering the
///   global default mode (preserving mixed public + private fleets on a Hub).
/// - Enforces strict fail-shut `derp_mode = "private"` (zero fallback to public DERP).
fn read_derp_key_arg(
    derp_key: Option<&str>,
    derp_key_file: Option<&Path>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(path) = derp_key_file {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("cannot stat --derp-key-file '{}': {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlinked --derp-key-file '{}'", path.display()).into());
        }
        if !meta.file_type().is_file() || meta.len() > 4096 {
            return Err(format!(
                "--derp-key-file '{}' must be a regular file <= 4096 bytes",
                path.display()
            )
            .into());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read --derp-key-file '{}': {e}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).trim();
        if trimmed.is_empty() {
            return Err(format!("--derp-key-file '{}' is empty", path.display()).into());
        }
        if trimmed.contains(['\r', '\n', '\0']) {
            return Err(format!(
                "--derp-key-file '{}' cannot contain embedded CR, LF, or NUL",
                path.display()
            )
            .into());
        }
        return Ok(Some(trimmed.to_string()));
    }
    if let Some(raw) = derp_key {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.contains(['\r', '\n', '\0']) {
            return Err("--derp-key cannot contain CR, LF, or NUL".into());
        }
        return Ok(Some(trimmed.to_string()));
    }
    Ok(None)
}

fn resolve_strict_derp_cli_options(
    derp: Option<&str>,
    derp_ca: Option<&Path>,
    derp_pin: Option<&str>,
    derp_key: Option<&str>,
    derp_mode: Option<&str>,
    derp_server: Option<&str>,
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error>> {
    if let Some(spec) = derp.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(dm) = derp_mode.map(str::trim).filter(|s| !s.is_empty()) {
            let parsed = lattice_tailcat::DerpMode::parse(dm)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            if parsed != lattice_tailcat::DerpMode::Private {
                return Err(
                    "--derp / --tailcat-hosted enforces strict fail-shut private DERP (zero fallback to public or hybrid DERP)"
                        .into(),
                );
            }
        }
        let cfg_path = lattice_tailcat::peers::derp_config_file_path();
        let mut cfg = lattice_tailcat::DerpConfig::load_from(&cfg_path)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        let srv = cfg
            .upsert_from_cli_spec_with_auth(
                spec, derp_ca, derp_pin, derp_key, None, None, None, None,
            )
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        cfg.save_to(&cfg_path)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        return Ok((Some("private".to_string()), Some(srv.id)));
    }

    let clean_server = derp_server
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if (derp_ca.is_some()
        || derp_pin.is_some_and(|p| !p.trim().is_empty())
        || derp_key.is_some_and(|k| !k.trim().is_empty()))
        && let Some(ref srv_ref) = clean_server
    {
        let cfg_path = lattice_tailcat::peers::derp_config_file_path();
        let mut cfg = lattice_tailcat::DerpConfig::load_from(&cfg_path)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        let srv = cfg
            .upsert_from_cli_spec_with_auth(
                srv_ref, derp_ca, derp_pin, derp_key, None, None, None, None,
            )
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        cfg.save_to(&cfg_path)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        return Ok((Some("private".to_string()), Some(srv.id)));
    }

    let resolved_mode = match derp_mode.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dm) => Some(
            lattice_tailcat::DerpMode::parse(dm)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
                .as_str()
                .to_string(),
        ),
        None if clean_server.is_some() => Some("private".to_string()),
        None => None,
    };
    Ok((resolved_mode, clean_server))
}

fn extract_token_with_prefix(raw: &str, prefix: &str) -> String {
    let trimmed = raw.trim();
    if let Some(idx) = trimmed.find(prefix) {
        let rest = &trimmed[idx..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')))
            .unwrap_or(rest.len());
        return rest[..end].to_string();
    }
    trimmed.to_string()
}

/// `lattice up`, `lattice join`, `lattice stop`, `lattice host ...`, and the host half of `lattice tailcat serve` (ADR-0022).
/// Returns true when the command was fully handled here.
fn run_host_commands(cli: &Cli, bind: &BindContext) -> Result<bool, Box<dyn std::error::Error>> {
    match &cli.command {
        Some(Commands::Join {
            name,
            address,
            self_hosted,
            mtls_bundle,
            derp_key,
            derp_key_file,
            relay_only,
            passphrase,
            ca,
            pin,
            remote_port,
        }) => {
            if *relay_only {
                unsafe {
                    std::env::set_var("LATTICE_TAILCAT_RELAY_ONLY", "1");
                }
            }
            let clean_name = name.trim();
            if clean_name.is_empty() {
                return Err("computer name cannot be empty".into());
            }
            let clean_addr = extract_token_with_prefix(address, "tc");
            if clean_addr.is_empty() {
                return Err("Tailcat address cannot be empty".into());
            }
            let resolved_key =
                read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
            let (resolved_derp_mode, resolved_derp_server) = resolve_strict_derp_cli_options(
                self_hosted.as_deref(),
                ca.as_deref(),
                pin.as_deref(),
                resolved_key.as_deref(),
                None,
                None,
            )?;

            if mtls_bundle.is_some() || resolved_derp_mode.is_some() || resolved_derp_server.is_some() {
                let mut body_obj = Map::new();
                body_obj.insert("label".to_string(), json!(clean_name));
                body_obj.insert("mode".to_string(), json!("tailcat"));
                body_obj.insert("tailcat".to_string(), json!(clean_addr));
                let mut eff_remote_port = remote_port.unwrap_or(DEFAULT_LATTICE_PORT);

                if let Some(ref dm) = resolved_derp_mode {
                    body_obj.insert("derp_mode".to_string(), json!(dm));
                }
                if let Some(ref ds) = resolved_derp_server {
                    body_obj.insert("derp_server".to_string(), json!(ds));
                }

                if let Some(raw_bundle) = mtls_bundle.as_deref() {
                    let clean_bundle = extract_token_with_prefix(raw_bundle, "ltmtls1:");
                    let decoded = lattice_ipc::pairing::decode_pairing_bundle(
                        &clean_bundle,
                        passphrase.as_deref(),
                    )
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    if remote_port.is_none() && decoded.mtls_port > 0 {
                        eff_remote_port = decoded.mtls_port;
                    }
                    body_obj.insert("mtls".to_string(), json!(true));
                    body_obj.insert("mtls_required".to_string(), json!(true));
                    if decoded.mtls_port > 0 {
                        body_obj.insert("mtls_port".to_string(), json!(decoded.mtls_port));
                    }
                    if !decoded.server_name.trim().is_empty() {
                        body_obj.insert("mtls_server_name".to_string(), json!(decoded.server_name));
                    }
                    if !decoded.server_fingerprint_sha256.trim().is_empty() {
                        body_obj.insert(
                            "mtls_fingerprint".to_string(),
                            json!(decoded.server_fingerprint_sha256),
                        );
                    }
                    body_obj.insert(
                        "mtls_certs".to_string(),
                        json!({
                            "ca_pem": decoded.ca_pem,
                            "cert_pem": decoded.client_cert_pem,
                            "key_pem": decoded.client_key_pem,
                        }),
                    );
                }
                body_obj.insert("remote_port".to_string(), json!(eff_remote_port));
                let body_bytes = ZeroizingBytes(serde_json::to_vec(&Value::Object(body_obj))?);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let (status, resp) = rt.block_on(hub_http_request_json(
                    &bind.runtime_dir,
                    bind.web_port,
                    "POST",
                    "/api/machines",
                    Some(body_bytes.as_slice()),
                ))?;
                drop(body_bytes);
                if status >= 400 {
                    let msg = resp
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("failed to join computer");
                    return Err(format!("POST /api/machines failed (HTTP {status}): {msg}").into());
                }
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    let id = resp["id"].as_str().unwrap_or("?");
                    let mut badges: Vec<String> = vec!["Tailcat".to_string()];
                    if mtls_bundle.is_some() {
                        badges.push("mTLS fail-shut".to_string());
                    }
                    if let Some(ref ds) = resolved_derp_server {
                        badges.push(format!("private DERP: {ds}"));
                    }
                    println!("Joined '{clean_name}' ({id}) · {}", badges.join(" · "));
                }
            } else {
                let resp = call_session_rpc_sync(
                    bind,
                    "machines.add",
                    json!({
                        "label": clean_name,
                        "mode": "tailcat",
                        "tailcat": clean_addr,
                        "remote_port": remote_port.unwrap_or(DEFAULT_LATTICE_PORT),
                    }),
                )?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    check_rpc_error(&resp)?;
                    let id = resp
                        .get("result")
                        .and_then(|r| r.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    println!("Joined '{clean_name}' ({id}) · Tailcat");
                }
            }
            Ok(true)
        }
        Some(Commands::Up {
            mode: up_preset,
            self_hosted,
            port,
            ca,
            pin,
            derp_key,
            derp_key_file,
            relay_only,
            ttl,
            key,
            mtls,
            mtls_port,
            label,
            passphrase,
            regenerate,
            profile,
            pair_window,
            allow_multi_pair,
            max_remote_controllers,
            derp_mode,
            derp_server,
        }) => {
            if *relay_only {
                unsafe {
                    std::env::set_var("LATTICE_TAILCAT_RELAY_ONLY", "1");
                }
            }
            if bind.machine.is_some() {
                return Err(
                    "lattice up only starts Lattice on the local system (run it directly on the target machine)"
                        .into(),
                );
            }
            let is_secure_preset = matches!(up_preset, Some(UpPreset::Secure));
            if let Some(mp) = mtls_port {
                lattice_daemon::validate_unprivileged_port(
                    *mp,
                    lattice_daemon::current_process_is_root(),
                )?;
            }
            if let Some(ttl_raw) = ttl {
                let ttl_secs = lattice_tailcat::parse_duration_secs(ttl_raw)
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                if ttl_secs > 0 {
                    unsafe {
                        std::env::set_var("LATTICE_TAILCAT_TTL_SECS", ttl_secs.to_string());
                    }
                }
            }
            // Prepare default 5-minute 1-UI pair-once window & DERP overrides before bringing up host/Tailcat
            let window_secs = lattice_tailcat::parse_duration_secs(pair_window)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            let mut peer_reg = lattice_tailcat::PeerRegistry::load()
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            let is_lockdown = profile
                .as_deref()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("lockdown"));
            // `lattice up secure` strictly enforces pair-once + single active controller lock.
            let effective_allow_multi = if is_secure_preset { false } else { *allow_multi_pair };
            let effective_max_ctrl = if is_lockdown {
                0
            } else if is_secure_preset {
                1
            } else {
                *max_remote_controllers
            };
            let effective_win = if is_lockdown { 0 } else { window_secs };
            peer_reg.prepare_for_serve(effective_win, effective_allow_multi, effective_max_ctrl, false);
            peer_reg
                .save()
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

            let resolved_key =
                read_derp_key_arg(derp_key.as_deref(), derp_key_file.as_deref())?;
            let (resolved_derp_mode, resolved_derp_server) = resolve_strict_derp_cli_options(
                self_hosted.as_deref(),
                ca.as_deref(),
                pin.as_deref(),
                resolved_key.as_deref(),
                derp_mode.as_deref(),
                derp_server.as_deref(),
            )?;
            let custom_derp_override =
                resolved_derp_mode.is_some() || resolved_derp_server.is_some();
            if let Some(ref dm) = resolved_derp_mode {
                unsafe {
                    std::env::set_var("LATTICE_TAILCAT_DERP_MODE", dm);
                }
            }
            if let Some(ref ds) = resolved_derp_server {
                unsafe {
                    std::env::set_var("LATTICE_TAILCAT_DERP_SERVER", ds);
                }
            }
            if let Some(ref dk) = resolved_key {
                unsafe {
                    std::env::set_var("LATTICE_TAILCAT_DERP_KEY", dk);
                }
            }
            if let Some(prof_name) = profile {
                unsafe {
                    std::env::set_var("LATTICE_PROFILE", prof_name);
                }
                if let Some(prof) = lattice_storage::find_builtin_profile(prof_name)
                    && !prof.allow_public_derp
                    && resolved_derp_mode.is_none()
                {
                    unsafe {
                        std::env::set_var("LATTICE_TAILCAT_DERP_MODE", "private");
                    }
                }
            }

            let existing_mtls_disc = lattice_ipc::tls::load_mtls_discovery(&bind.runtime_dir);
            let armed_or_live_mtls = existing_mtls_disc.as_ref().is_some_and(|d| {
                d.enabled
                    && (d.pid == 0
                        || (d.pid > 1 && lattice_core::platform::pid_is_alive(d.pid)))
            });
            let explicit_mtls = is_secure_preset || *mtls;
            let want_mtls = explicit_mtls
                || lattice_ipc::tls::mtls_env_enabled()
                || armed_or_live_mtls;
            // If a stopped previous `lattice up secure` left a dead-PID mtls.json behind and the
            // user now explicitly ran normal `lattice up` (without `secure` / `--mtls`), clean the stale manifest.
            if !want_mtls && existing_mtls_disc.is_some() {
                lattice_ipc::tls::remove_mtls_discovery(&bind.runtime_dir);
            }

            let tls_dir = lattice_ipc::tls::default_tls_dir();
            if want_mtls {
                // Ensure host PKI exists before starting daemon/host in fail-shut mTLS mode.
                if !tls_dir.join("ca.crt").exists()
                    || !tls_dir.join("ca.key").exists()
                    || !tls_dir.join("ui.crt").exists()
                {
                    let host_label = std::env::var("HOSTNAME")
                        .or_else(|_| std::env::var("USER"))
                        .unwrap_or_else(|_| "lattice-host".to_string());
                    let _ = lattice_ipc::x509::init_pki_dir(
                        &tls_dir,
                        &host_label,
                        3650,
                        365,
                        lattice_ipc::x509::KeyAlg::P256,
                        false,
                    )
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                }
                unsafe {
                    std::env::set_var("LATTICE_MTLS", "1");
                    if !lattice_ipc::tls::mtls_env_required_explicit_false() {
                        std::env::set_var("LATTICE_MTLS_REQUIRED", "1");
                    }
                }
            }

            let effective_port = port.unwrap_or(cli.web_port);
            lattice_daemon::validate_unprivileged_port(
                effective_port,
                lattice_daemon::current_process_is_root(),
            )?;
            let include_sys =
                host::is_system_default_runtime(cli.runtime_dir.is_some(), &bind.runtime_dir);
            let opts = host_options(cli, bind, "127.0.0.1", effective_port);
            let mut out = host::up_local(&opts, include_sys)?;

            // If standalone host was already running in plaintext HTTP mode and --mtls was requested,
            // restart the host cleanly so it immediately binds fail-shut TLS 1.3 PQC mTLS.
            if want_mtls
                && out["mode"].as_str() == Some("standalone")
                && out["host"]["mtls"].as_bool() != Some(true)
            {
                let _ = host::stop_host(&opts);
                let restarted = host::ensure_host(&opts)?;
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("host".to_string(), restarted);
                }
            }

            // Persist fail-shut mTLS settings on the local daemon when mTLS is active.
            if want_mtls {
                let rt_dir = bind.runtime_dir.clone();
                let tls_dir_str = tls_dir.display().to_string();
                let req_flag = !lattice_ipc::tls::mtls_env_required_explicit_false();
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let _ = rt.block_on(async move {
                        if let Ok(mut c) = ControlClient::connect_and_auth_cli(&rt_dir, "cli").await
                        {
                            let _ = c
                                .call(
                                    "settings.update",
                                    json!({
                                        "mtls_enabled": true,
                                        "mtls_required": req_flag,
                                        "mtls_tls_dir": tls_dir_str,
                                    }),
                                )
                                .await;
                        }
                    });
                }
            }

            // If a named profile was requested on `lattice up --profile <name>`, apply it on the live daemon!
            if let Some(prof_name) = profile {
                let rt_dir = bind.runtime_dir.clone();
                let pname = prof_name.clone();
                let apply_rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let apply_res = apply_rt.block_on(async move {
                    let mut c = ControlClient::connect_and_auth_cli(&rt_dir, "cli").await?;
                    c.call("profile.apply", json!({ "name": pname })).await
                })?;
                if let Some(err) = apply_res.get("error").filter(|e| !e.is_null()) {
                    return Err(err["message"]
                        .as_str()
                        .unwrap_or("failed to apply security profile")
                        .into());
                }
                out["security_profile"] = apply_res["result"]["applied"].clone();
            }
            let mode = out["mode"].as_str().unwrap_or("standalone").to_string();
            let warnings: Vec<String> = out["services"]["warnings"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            let mut local_bind = bind.clone();
            local_bind.web_port = effective_port;

            let mut service_live_mtls_port: Option<u16> = None;
            if warnings.is_empty() && want_mtls && mode == "service" {
                let mut patch_body = json!({
                    "mtls": true,
                    "mtls_required": !lattice_ipc::tls::mtls_env_required_explicit_false(),
                });
                if let Some(mp) = mtls_port {
                    patch_body["mtls_port"] = json!(mp);
                }
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let body_bytes = serde_json::to_vec(&patch_body)?;
                    let rt_dir = bind.runtime_dir.clone();
                    if let Ok((st, parsed)) = rt.block_on(hub_http_request_json(
                        &rt_dir,
                        effective_port,
                        "PATCH",
                        "/api/machines/local",
                        Some(&body_bytes),
                    )) && st < 400
                    {
                        service_live_mtls_port = parsed
                            .get("mtls_port")
                            .and_then(Value::as_u64)
                            .and_then(|n| u16::try_from(n).ok())
                            .filter(|&p| p > 0);
                    }
                }
            }

            let actual_mtls_port: Option<u16> = if want_mtls {
                service_live_mtls_port
                    .or_else(|| {
                        lattice_ipc::tls::load_mtls_discovery(&bind.runtime_dir)
                            .and_then(|d| d.web_mtls_port)
                            .filter(|&p| p > 0)
                    })
                    .or(*mtls_port)
                    .or(Some(effective_port))
            } else {
                None
            };

            let mut tunnel_token: Option<String> = None;
            let mut tunnel_note: Option<String> = None;

            if warnings.is_empty() {
                let tailcat_port = actual_mtls_port.unwrap_or(effective_port);
                if mode == "service" {
                    // Established service: start/rebind Tailcat when --mtls, --derp, or --regenerate, else inspect status
                    let rpc_res = if *regenerate || want_mtls || custom_derp_override {
                        call_session_rpc_sync(
                            &local_bind,
                            "machines.tailcat.start",
                            json!({
                                "regenerate": *regenerate,
                                "target_port": tailcat_port,
                                "derp_mode": resolved_derp_mode,
                                "derp_server": resolved_derp_server,
                                "ttl": ttl,
                            }),
                        )
                    } else {
                        call_session_rpc_sync(&local_bind, "machines.tailcat.status", json!({}))
                    };
                    if let Ok(resp) = rpc_res {
                        let addr = resp
                            .get("result")
                            .and_then(|r| r.get("address"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let connected = resp
                            .get("result")
                            .and_then(|r| r.get("connected"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if connected || *regenerate || want_mtls || custom_derp_override {
                            tunnel_token = addr;
                        }
                    }
                } else if bind.bus_sock.exists() {
                    // Legacy Web/Bun host with control bus
                    match call_session_rpc_sync(
                        &local_bind,
                        "machines.tailcat.start",
                        json!({
                            "regenerate": *regenerate,
                            "target_port": tailcat_port,
                            "derp_mode": resolved_derp_mode,
                            "derp_server": resolved_derp_server,
                        }),
                    ) {
                        Ok(resp) => {
                            tunnel_token = resp
                                .get("result")
                                .and_then(|r| r.get("address"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            if tunnel_token.is_none() {
                                if let Some(err) = resp
                                    .get("error")
                                    .and_then(|e| e.get("message").or(Some(e)))
                                    .and_then(Value::as_str)
                                {
                                    tunnel_note = Some(err.to_string());
                                }
                            }
                        }
                        Err(e) => {
                            tunnel_note = Some(e.to_string());
                        }
                    }
                } else {
                    // Pure-Rust headless `lattice-host`: launch detached `lattice tailcat serve`
                    match host::ensure_detached_tailcat_serve(
                        &bind.runtime_dir,
                        key,
                        tailcat_port,
                        *regenerate,
                        custom_derp_override,
                    ) {
                        Ok(addr) => tunnel_token = Some(addr),
                        Err(e) => tunnel_note = Some(e.to_string()),
                    }
                }
            }

            let mut pairing_bundle: Option<lattice_ipc::pairing::GeneratedPairingBundle> = None;
            if warnings.is_empty() && explicit_mtls {
                let host_label = std::env::var("HOSTNAME")
                    .or_else(|_| std::env::var("USER"))
                    .unwrap_or_else(|_| "lattice-host".to_string());
                let bundle_port = actual_mtls_port.unwrap_or(effective_port);
                let paired = lattice_ipc::pairing::generate_host_ui_pairing_bundle(
                    &tls_dir,
                    &host_label,
                    label,
                    "localhost",
                    bundle_port,
                    90,
                    lattice_ipc::x509::KeyAlg::P256,
                    passphrase.as_deref(),
                )
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                let _ = lattice_storage::append_audit_event(
                    lattice_storage::AuditSeverity::Info,
                    "tls.pair_issued",
                    "cli",
                    Some(&paired.client_cn),
                    Some(&paired.client_fingerprint_sha256),
                    "local",
                    "ok",
                    Some(&format!(
                        "via=up_mtls encrypted={} mtls_port={}",
                        paired.encrypted, paired.mtls_port
                    )),
                );
                pairing_bundle = Some(paired);
            }

            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "tunnel_token".to_string(),
                    tunnel_token
                        .as_ref()
                        .map(|t| Value::String(t.clone()))
                        .unwrap_or(Value::Null),
                );
                obj.insert("secure".to_string(), Value::Bool(is_secure_preset));
                obj.insert("mtls".to_string(), Value::Bool(want_mtls));
                obj.insert(
                    "mtls_required".to_string(),
                    Value::Bool(want_mtls && !lattice_ipc::tls::mtls_env_required_explicit_false()),
                );
                if let Some(mp) = actual_mtls_port {
                    obj.insert("mtls_port".to_string(), Value::from(mp));
                }
                if let Some(ref p) = pairing_bundle {
                    obj.insert(
                        "client_cert_bundle".to_string(),
                        Value::String(p.bundle.as_str().to_string()),
                    );
                    obj.insert(
                        "server_fingerprint_sha256".to_string(),
                        Value::String(p.server_fingerprint_sha256.clone()),
                    );
                    obj.insert("client_cn".to_string(), Value::String(p.client_cn.clone()));
                    obj.insert("encrypted".to_string(), Value::Bool(p.encrypted));
                }
                if let Some(ref dm) = resolved_derp_mode {
                    obj.insert("derp_mode".to_string(), Value::String(dm.clone()));
                }
                if let Some(ref ds) = resolved_derp_server {
                    obj.insert("derp_server".to_string(), Value::String(ds.clone()));
                }
                if let Some(ref note) = tunnel_note {
                    obj.insert("tunnel_warning".to_string(), Value::String(note.clone()));
                }
            }

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if !warnings.is_empty() {
                for w in &warnings {
                    eprintln!("! {w}");
                }
            } else {
                let derp_tag = resolved_derp_server
                    .as_deref()
                    .map(|ds| format!("private DERP: {ds}, fail-shut"));
                let header = if mode == "service" {
                    let verb = if out["already_running"].as_bool() == Some(true) {
                        "Lattice service is running"
                    } else {
                        "Lattice service resumed"
                    };
                    match (want_mtls, derp_tag.as_deref()) {
                        (true, Some(dt)) => {
                            format!("{verb} (SECURE · TLS 1.3 PQC mTLS fail-shut · {dt})")
                        }
                        (true, None) => format!(
                            "{verb} (SECURE · TLS 1.3 PQC mTLS fail-shut · pair-once · 1 controller)"
                        ),
                        (false, Some(dt)) => format!("{verb} (Tailcat · {dt})"),
                        (false, None) => verb.to_string(),
                    }
                } else {
                    let listen = out["listen"].as_str().unwrap_or("127.0.0.1:3478");
                    match (want_mtls, derp_tag.as_deref()) {
                        (true, Some(dt)) => format!(
                            "Lattice is up (SECURE · https://{listen} · PQC mTLS fail-shut · {dt})"
                        ),
                        (true, None) => format!(
                            "Lattice is up (SECURE · https://{listen} · PQC mTLS fail-shut · pair-once · 1 controller)"
                        ),
                        (false, Some(dt)) => {
                            format!("Lattice is up (http://{listen} · Tailcat · {dt})")
                        }
                        (false, None) => format!("Lattice is up (http://{listen} · Tailcat)"),
                    }
                };
                println!("{header}");

                if let Some(ref tok) = tunnel_token {
                    println!("  Address     : {tok}");
                } else if let Some(ref note) = tunnel_note {
                    eprintln!("  Tunnel unavailable: {note}");
                }
                if let Some(ref p) = pairing_bundle {
                    println!("  Client cert : {}", p.bundle.as_str());
                }

                if tunnel_token.is_some() {
                    println!("\nConnect in 3 steps:");
                    match (pairing_bundle.is_some(), self_hosted.as_deref()) {
                        (true, Some(url)) => {
                            println!("  1. Open Lattice Web UI -> Add computer -> Tailcat -> toggle mTLS ON");
                            println!("  2. Paste Address + Client cert (private DERP & certs auto-fill; zero fallback)");
                            println!("  3. Click Connect (or CLI: lattice join <name> <address> --self-hosted {url} --mtls-bundle <cert>)");
                        }
                        (true, None) => {
                            println!("  1. Open Lattice Web UI -> Add computer -> Tailcat -> toggle mTLS ON");
                            println!("  2. Paste Address + Client cert (certs, port & SHA-256 pin auto-fill)");
                            println!("  3. Click Connect (or CLI: lattice join <name> <address> --mtls-bundle <cert>)");
                        }
                        (false, Some(url)) => {
                            println!("  1. Open Lattice Web UI -> Add computer -> Tailcat");
                            println!("  2. Paste Address (private DERP auto-detects; fail-shut, zero fallback)");
                            println!("  3. Click Connect (or CLI: lattice join <name> <address> --self-hosted {url})");
                        }
                        (false, None) => {
                            println!("  1. Open Lattice Web UI -> Add computer -> Tailcat");
                            println!("  2. Paste Address above");
                            println!("  3. Click Connect (or CLI: lattice join <name> <address>)");
                        }
                    }
                }
            }
            if !warnings.is_empty() {
                std::process::exit(1);
            }
            Ok(true)
        }
        Some(Commands::Stop { force }) => {
            if bind.machine.is_some() {
                return Err(
                    "lattice stop only shuts down Lattice on the local system (run it directly on the target machine)"
                        .into(),
                );
            }
            let include_sys =
                host::is_system_default_runtime(cli.runtime_dir.is_some(), &bind.runtime_dir);
            let opts = host_options(cli, bind, "127.0.0.1", cli.web_port);
            let out = host::stop_all_local(&opts, include_sys, *force)?;
            let warnings: Vec<&str> = out["services"]["warnings"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                if out["stopped"].as_bool() == Some(true) {
                    println!("All lattice services stopped");
                } else if warnings.is_empty() {
                    println!("All lattice services are already stopped");
                }
                for w in &warnings {
                    eprintln!("! {w}");
                }
            }
            if !warnings.is_empty() {
                std::process::exit(1);
            }
            Ok(true)
        }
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
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else if out["stopped"].as_bool() == Some(true) {
                        println!("Lattice host process has stopped");
                    } else {
                        println!("Lattice host process is not running");
                    }
                }
                HostAction::Status { port, bind: addr } => {
                    let out = host::host_status(&host_options(cli, bind, addr, port.unwrap_or(cli.web_port)))?;
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                HostAction::ServeRust { port, bind: addr } => {
                    let mut cfg = lattice_host::HostServeConfig::default();
                    cfg.bind = addr.clone();
                    cfg.port = *port;
                    cfg.runtime_dir = bind.runtime_dir.clone();
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(lattice_host::serve_headless_host(cfg, None))
                        .map_err(|e| std::io::Error::other(e))?;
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
        | Commands::Completions { .. }
        | Commands::Presence
        | Commands::Devices { .. }
        | Commands::Batch { .. }
        | Commands::Dag { .. }
        | Commands::Watch { .. }
        | Commands::Notify { .. }
        | Commands::SecretPrompt { .. }
        | Commands::Bindings
        | Commands::Events
        | Commands::Rpc { .. }
        | Commands::Up { .. }
        | Commands::Join { .. }
        | Commands::Stop { .. }
        | Commands::Host { .. }
        | Commands::Mcp { .. }
        | Commands::Hook { .. } => unreachable!(),
        // Dispatched to the bundled daemon in main() before clap parsing.
        Commands::Daemon { .. } => unreachable!(),
        Commands::Doctor => {
            run_doctor(&runtime_dir, cli.json).await?;
        }
        Commands::Upgrade {
            check,
            force,
            from_source,
            allow_dirty,
            no_restart,
            repo_dir,
            target_bin,
            rollback,
        } => {
            if rollback {
                let res = lattice_daemon::updater::rollback_binary(
                    target_bin.as_deref(),
                    !no_restart,
                );
                match res {
                    Ok(msg) => {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({
                                    "ok": true,
                                    "phase": "rolled_back",
                                    "message": msg
                                }))?
                            );
                        } else {
                            println!("✓ {msg}");
                        }
                    }
                    Err(e) => {
                        if cli.json {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({
                                    "ok": false,
                                    "phase": "failed",
                                    "error": e
                                }))?
                            );
                            std::process::exit(1);
                        }
                        return Err(e.into());
                    }
                }
                return Ok(());
            }

            if check {
                let st = tokio::task::spawn_blocking(move || {
                    lattice_daemon::updater::check_for_update(
                        repo_dir.as_deref(),
                        target_bin.as_deref(),
                    )
                })
                .await?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!(
                        "Lattice CLI: v{} ({})",
                        st.current_version, st.current_revision
                    );
                    if let Some(ref lv) = st.latest_version {
                        let lr = st.latest_revision.as_deref().unwrap_or("-");
                        println!(
                            "Latest     : v{lv} ({lr}) [{}]",
                            st.source.as_deref().unwrap_or("unknown")
                        );
                    }
                    if st.available {
                        println!("Status     : update available — run `lattice upgrade` to install");
                    } else if let Some(ref e) = st.error {
                        println!("Status     : check failed ({e})");
                    } else {
                        println!("Status     : ✓ up to date");
                    }
                }
                return Ok(());
            }

            let opts = lattice_daemon::updater::UpgradeOptions {
                force,
                from_source,
                allow_dirty,
                restart_service: !no_restart,
                repo_dir,
                target_bin,
                runtime_dir: Some(runtime_dir.clone()),
            };
            let updater_rt = lattice_daemon::updater::UpdaterRuntime::new();
            let rt_bg = updater_rt.clone();
            let mut upgrade_handle = tokio::task::spawn_blocking(move || {
                lattice_daemon::updater::perform_upgrade(Some(&rt_bg), opts, false)
            });

            let st = if cli.json {
                upgrade_handle.await?
            } else {
                use std::io::{IsTerminal, Write};
                let is_tty = std::io::stderr().is_terminal();

                struct CursorGuard(bool);
                impl Drop for CursorGuard {
                    fn drop(&mut self) {
                        if self.0 {
                            eprint!("\x1b[?25h\x1b[0m");
                            let _ = std::io::stderr().flush();
                        }
                    }
                }
                let _cursor_guard = CursorGuard(is_tty);
                if is_tty {
                    eprint!("\x1b[?25l");
                    let _ = std::io::stderr().flush();
                }

                // Truecolor 0->100% gradient progress bar (electric cyan -> violet -> emerald)
                let render_bar = |pct: f64, phase_text: &str, detail: Option<&str>, elapsed_s: f64, done: bool| {
                    let clamped = pct.clamp(0.0, 100.0);
                    const WIDTH: usize = 32;
                    let filled_f = (clamped / 100.0) * (WIDTH as f64);
                    let filled = filled_f.floor() as usize;
                    let frac = filled_f - (filled as f64);

                    let mut bar = String::with_capacity(WIDTH * 24);
                    for i in 0..WIDTH {
                        let t = i as f64 / (WIDTH.saturating_sub(1).max(1) as f64);
                        // Smooth 3-stop gradient: cyan (56,189,248) -> indigo (129,140,248) -> emerald (52,211,153)
                        let (r, g, b) = if done {
                            // Completed state: rich glowing emerald gradient
                            let r = (16.0 + t * 36.0) as u8;
                            let g = (185.0 + t * 40.0) as u8;
                            let b = (129.0 + t * 30.0) as u8;
                            (r, g, b)
                        } else if t < 0.5 {
                            let u = t * 2.0;
                            (
                                (56.0 + (129.0 - 56.0) * u) as u8,
                                (189.0 + (140.0 - 189.0) * u) as u8,
                                248u8,
                            )
                        } else {
                            let u = (t - 0.5) * 2.0;
                            (
                                (129.0 + (52.0 - 129.0) * u) as u8,
                                (140.0 + (211.0 - 140.0) * u) as u8,
                                (248.0 + (153.0 - 248.0) * u) as u8,
                            )
                        };
                        if i < filled {
                            bar.push_str(&format!("\x1b[38;2;{r};{g};{b}m█"));
                        } else if i == filled && filled < WIDTH && frac >= 0.25 && !done {
                            let ch = if frac >= 0.75 {
                                "▓"
                            } else if frac >= 0.5 {
                                "▒"
                            } else {
                                "░"
                            };
                            bar.push_str(&format!("\x1b[38;2;{r};{g};{b}m{ch}"));
                        } else {
                            bar.push_str("\x1b[38;2;58;64;78m░");
                        }
                    }
                    bar.push_str("\x1b[0m");

                    let pct_int = clamped.round() as u8;
                    let pct_color = if done {
                        "\x1b[1;38;2;52;211;153m"
                    } else if pct_int >= 75 {
                        "\x1b[1;38;2;129;140;248m"
                    } else {
                        "\x1b[1;38;2;56;189;248m"
                    };
                    let detail_suffix = detail
                        .filter(|s| !s.is_empty())
                        .map(|d| format!(" \x1b[38;2;148;163;184m· {d}\x1b[0m"))
                        .unwrap_or_default();
                    let icon = if done {
                        "\x1b[1;38;2;52;211;153m✓\x1b[0m"
                    } else {
                        "\x1b[1;38;2;56;189;248m⚡\x1b[0m"
                    };
                    eprint!(
                        "\r\x1b[2K  {icon} [{bar}] {pct_color}{pct_int:>3}%\x1b[0m  \x1b[1m{phase_text}\x1b[0m{detail_suffix} \x1b[38;2;100;116;139m({elapsed_s:.1}s)\x1b[0m"
                    );
                    let _ = std::io::stderr().flush();
                };

                let phase_label = |phase: &str, ver: Option<&str>| -> String {
                    let v_tag = ver
                        .filter(|s| !s.is_empty())
                        .map(|v| format!(" v{v}"))
                        .unwrap_or_default();
                    match phase {
                        "idle" | "checking" => "Checking updates".to_string(),
                        "downloading" => format!("Downloading{v_tag}"),
                        "building" => format!("Building{v_tag}"),
                        "verifying" => "Verifying binary".to_string(),
                        "installing" => "Installing binary".to_string(),
                        "restarting" => "Relaunching Lattice".to_string(),
                        "installed" => format!("Upgraded{v_tag}"),
                        "up_to_date" => "Up to date".to_string(),
                        other => format!("Upgrading ({other})"),
                    }
                };

                let started = std::time::Instant::now();
                let mut phase_started = started;
                let mut last_phase = String::new();
                let mut display_pct: f64 = 0.0;
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(55));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                let final_st = loop {
                    tokio::select! {
                        res = &mut upgrade_handle => {
                            let st = res?;
                            if is_tty {
                                if st.phase == "installed" {
                                    // Smoothly sweep remaining progress to bright emerald 100%
                                    let target_ver = st.latest_version.as_deref();
                                    let finish_label = phase_label("installed", target_ver);
                                    while display_pct < 99.5 {
                                        display_pct = (display_pct + ((100.0 - display_pct) * 0.35).max(3.5)).min(100.0);
                                        render_bar(display_pct, &finish_label, Some("Relaunched"), started.elapsed().as_secs_f64(), display_pct >= 99.5);
                                        tokio::time::sleep(std::time::Duration::from_millis(28)).await;
                                    }
                                    render_bar(100.0, &finish_label, Some("Relaunched"), started.elapsed().as_secs_f64(), true);
                                    eprintln!();
                                } else if st.phase == "up_to_date" {
                                    render_bar(100.0, "Up to date", None, started.elapsed().as_secs_f64(), true);
                                    eprintln!();
                                } else {
                                    eprint!("\r\x1b[2K");
                                    let _ = std::io::stderr().flush();
                                }
                            }
                            break st;
                        }
                        _ = tick.tick() => {
                            let snap = updater_rt.snapshot();
                            let cur_phase = snap.phase.clone();
                            let latest_v = snap.latest_version.as_deref();
                            if cur_phase != last_phase {
                                last_phase = cur_phase.clone();
                                phase_started = std::time::Instant::now();
                                if !is_tty && !matches!(cur_phase.as_str(), "idle" | "available" | "installed" | "up_to_date" | "failed" | "rolled_back") {
                                    eprintln!("  [{:>3}%] {}", snap.progress_pct, phase_label(&cur_phase, latest_v));
                                }
                            }
                            if is_tty && !matches!(cur_phase.as_str(), "installed" | "up_to_date" | "failed" | "rolled_back") {
                                let p_elapsed = phase_started.elapsed().as_secs_f64();
                                // Combine real updater progress_pct with smooth asymptotic motion for long phases
                                let synthetic_target = match cur_phase.as_str() {
                                    "idle" | "checking" => 4.0 + (p_elapsed * 3.0).min(10.0),
                                    "downloading" => (snap.progress_pct as f64).max(15.0 + (p_elapsed * 2.5).min(62.0)),
                                    "building" => 15.0 + 64.0 * (1.0 - (-p_elapsed / 42.0).exp()),
                                    "verifying" => 85.0 + (p_elapsed * 2.0).min(4.0),
                                    "installing" => 91.0 + (p_elapsed * 1.5).min(3.0),
                                    "restarting" => 95.0 + (p_elapsed * 1.0).min(3.5),
                                    _ => snap.progress_pct as f64,
                                };
                                let target_pct = synthetic_target.max(snap.progress_pct as f64).min(99.0);
                                if target_pct > display_pct {
                                    display_pct += ((target_pct - display_pct) * 0.22).max(0.4);
                                    if display_pct > target_pct {
                                        display_pct = target_pct;
                                    }
                                }
                                let label = phase_label(&cur_phase, latest_v);
                                render_bar(
                                    display_pct,
                                    &label,
                                    snap.progress_detail.as_deref(),
                                    started.elapsed().as_secs_f64(),
                                    false,
                                );
                            }
                        }
                    }
                };
                final_st
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                match st.phase.as_str() {
                    "installed" => {
                        // Execute the newly installed binary to confirm the relaunched version
                        let relaunched_ver = std::process::Command::new(&st.binary_path)
                            .arg("--version")
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                            .filter(|s| !s.is_empty());
                        if let Some(ver) = relaunched_ver {
                            println!(
                                "  ✓ Relaunched {} -> {} (backup saved for --rollback)",
                                ver, st.binary_path
                            );
                        } else {
                            println!(
                                "  ✓ Lattice upgraded cleanly -> {} (backup saved for --rollback)",
                                st.binary_path
                            );
                        }
                    }
                    "up_to_date" => println!(
                        "  ✓ Lattice v{} ({}) is already up to date (pass --force to reinstall)",
                        st.current_version, st.current_revision
                    ),
                    "rolled_back" => {
                        eprintln!(
                            "  ✗ Upgrade failed health check and was rolled back: {}",
                            st.error.as_deref().unwrap_or("unknown error")
                        );
                        std::process::exit(1);
                    }
                    _ => {
                        eprintln!(
                            "  ✗ Upgrade {}: {}",
                            st.phase,
                            st.error.as_deref().unwrap_or("unknown error")
                        );
                        std::process::exit(1);
                    }
                }
            }
        }
        Commands::Orchestrator { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                OrchestratorAction::Status => client.call("orchestrator.status", json!({})).await?,
                OrchestratorAction::Harnesses => client.call("harness.detect", json!({})).await?,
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
        }
        Commands::Ping => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client.call("system.ping", json!({})).await?;
            print_rpc_response(&resp)?;
        }
        Commands::Info => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = client.call("system.info", json!({})).await?;
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
        }
        Commands::Seat { action } => {
            let global_machine = cli.machine.clone();
            let web_port = cli.web_port;
            let resp = match action {
                SeatAction::Spawn {
                    role,
                    prompt,
                    harness,
                    model,
                    cwd,
                    workspace_mode,
                    timeout_secs,
                    wait,
                    no_notify,
                    machine,
                } => {
                    let target_machine = machine.or(global_machine);
                    let parent_seat = std::env::var("LATTICE_SEAT_ID")
                        .ok()
                        .filter(|s| !s.trim().is_empty());
                    let eff_cwd = cwd.map(|p| p.display().to_string()).or_else(|| {
                        if target_machine.is_none() {
                            std::env::current_dir().ok().map(|p| p.display().to_string())
                        } else {
                            None
                        }
                    });
                    let params = json!({
                        "role": role,
                        "prompt": prompt,
                        "parent_seat": parent_seat,
                        "harness": harness,
                        "model": model,
                        "cwd": eff_cwd,
                        "workspace_mode": workspace_mode,
                        "timeout_secs": timeout_secs,
                        "wait": wait,
                        "notify_parent": !no_notify,
                    });
                    if target_machine.is_some() {
                        let http_timeout = if wait {
                            std::time::Duration::from_secs(timeout_secs.saturating_add(25))
                        } else {
                            std::time::Duration::from_secs(35)
                        };
                        let mut res = call_daemon_or_remote_rpc_with_timeout(
                            &runtime_dir,
                            target_machine.as_deref(),
                            web_port,
                            "seat.spawn",
                            params,
                            http_timeout,
                        )
                        .await?;
                        if !wait
                            && let Some(ref m) = target_machine
                            && let Some(r_obj) = res.get_mut("result").and_then(|v| v.as_object_mut())
                            && let Some(sid) = r_obj.get("seat_id").and_then(|v| v.as_str()).map(String::from)
                        {
                            r_obj.insert(
                                "wait_cmd".to_string(),
                                json!(format!("lattice seat wait {sid} --machine {m} --timeout-ms 600000 --json")),
                            );
                        }
                        res
                    } else {
                        let rpc_timeout = if wait {
                            std::time::Duration::from_secs(timeout_secs.saturating_add(15))
                        } else {
                            std::time::Duration::from_secs(30)
                        };
                        let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                        client.call_with_timeout("seat.spawn", params, rpc_timeout).await?
                    }
                }
                SeatAction::List {
                    run_id,
                    parent,
                    all,
                    machine,
                } => {
                    let target_machine = machine.or(global_machine);
                    call_daemon_or_remote_rpc(
                        &runtime_dir,
                        target_machine.as_deref(),
                        web_port,
                        "seat.list",
                        json!({
                            "run_id": run_id,
                            "parent_seat": parent,
                            "include_inactive": all || run_id.is_some(),
                        }),
                    )
                    .await?
                }
                SeatAction::Status { seat_id, machine } => {
                    let target_machine = machine.or(global_machine);
                    call_daemon_or_remote_rpc(
                        &runtime_dir,
                        target_machine.as_deref(),
                        web_port,
                        "seat.status",
                        json!({ "seat_id": seat_id }),
                    )
                    .await?
                }
                SeatAction::Wait {
                    seat_ids,
                    any,
                    timeout_ms,
                    machine,
                } => {
                    let target_machine = machine.or(global_machine);
                    let params = json!({
                        "seat_ids": seat_ids,
                        "wait_all": !any,
                        "timeout_ms": timeout_ms,
                    });
                    if target_machine.is_some() {
                        call_daemon_or_remote_rpc_with_timeout(
                            &runtime_dir,
                            target_machine.as_deref(),
                            web_port,
                            "seat.wait",
                            params,
                            std::time::Duration::from_millis(timeout_ms.saturating_add(25_000)),
                        )
                        .await?
                    } else {
                        let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                        client
                            .call_with_timeout(
                                "seat.wait",
                                params,
                                std::time::Duration::from_millis(timeout_ms.saturating_add(5000)),
                            )
                            .await?
                    }
                }
                SeatAction::Read {
                    seat_id,
                    lines,
                    machine,
                } => {
                    let target_machine = machine.or(global_machine);
                    call_daemon_or_remote_rpc(
                        &runtime_dir,
                        target_machine.as_deref(),
                        web_port,
                        "seat.read",
                        json!({ "seat_id": seat_id, "lines": lines }),
                    )
                    .await?
                }
                SeatAction::Stop {
                    seat_id,
                    reason,
                    machine,
                } => {
                    let target_machine = machine.or(global_machine);
                    call_daemon_or_remote_rpc(
                        &runtime_dir,
                        target_machine.as_deref(),
                        web_port,
                        "seat.stop",
                        json!({ "seat_id": seat_id, "reason": reason }),
                    )
                    .await?
                }
                SeatAction::Get { seat_id } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                    client.call("seat.get", json!({ "seat_id": seat_id })).await?
                }
                SeatAction::Activity { seat_id } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                    client
                        .call("seat.activity", json!({ "seat_id": seat_id }))
                        .await?
                }
                SeatAction::Transcript { seat_id } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                    client
                        .call("seat.transcript.list", json!({ "seat_id": seat_id }))
                        .await?
                }
                SeatAction::Search { query, run } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                    client
                        .call(
                            "seat.transcript.query",
                            json!({ "query": query, "run_id": run }),
                        )
                        .await?
                }
                SeatAction::Swap { seat_id, to } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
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
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                    client
                        .call(
                            "seat.open_live_tui",
                            json!({ "seat_id": seat_id, "cols": cols, "rows": rows }),
                        )
                        .await?
                }
                SeatAction::Shell { seat_id, cwd } => {
                    let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
        }
        Commands::Trace { action } => match action {
            TraceAction::List {
                run,
                bundle,
                harness,
                seat,
                trace_id,
                kind,
                status,
                query,
                limit,
            } => {
                let mut client = connect_cli_or_seat(&runtime_dir).await?;
                let resp = client
                    .call(
                        "trace.list",
                        json!({
                            "run_id": run,
                            "bundle_id": bundle,
                            "harness": harness,
                            "seat_id": seat,
                            "trace_id": trace_id,
                            "kind": kind,
                            "status": status,
                            "query": query,
                            "limit": limit,
                        }),
                    )
                    .await?;
                print_rpc_response(&resp)?;
            }
            TraceAction::Status => {
                let mut client = connect_cli_or_seat(&runtime_dir).await?;
                let resp = client.call("trace.status", json!({})).await?;
                print_rpc_response(&resp)?;
            }
            TraceAction::Ingest {
                harness,
                event,
                seat,
                payload,
            } => {
                // Skip self-tracing when invoked inside an internal LLM-as-Judge decision subprocess
                if std::env::var("LATTICE_TRACE_SKIP").as_deref() == Ok("1") {
                    if harness.eq_ignore_ascii_case("agy")
                        && !std::io::IsTerminal::is_terminal(&std::io::stdout())
                    {
                        println!("{{}}");
                    }
                    return Ok(());
                }
                let raw = if let Some(p) = payload {
                    p
                } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                    let mut buf = String::new();
                    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf);
                    buf
                } else {
                    String::new()
                };
                let eff_seat = seat
                    .or_else(|| std::env::var("LATTICE_SEAT_ID").ok())
                    .or_else(|| std::env::var("LATTICE_TARGET").ok())
                    .filter(|s| !s.trim().is_empty());
                let params = lattice_daemon::trace_bridge::normalize_hook_payload(
                    &harness,
                    event.as_deref(),
                    eff_seat.as_deref(),
                    &raw,
                );
                // Never break a coding harness hook if the daemon is temporarily stopped
                if let Ok(mut client) = connect_cli_or_seat(&runtime_dir).await
                    && let Ok(resp) = client.call("trace.ingest", params).await
                    && std::io::IsTerminal::is_terminal(&std::io::stdout())
                {
                    print_rpc_response(&resp)?;
                } else if harness.eq_ignore_ascii_case("agy")
                    && !std::io::IsTerminal::is_terminal(&std::io::stdout())
                {
                    // Antigravity CLI expects a JSON object on stdout from every hook command
                    println!("{{}}");
                }
            }
            TraceAction::Enable {
                auto,
                harnesses,
                force,
            } => {
                let report = lattice_daemon::trace_bridge::enable_harness_traces(
                    &harnesses,
                    auto,
                    force,
                );
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "Lattice Tracing Enable (mode: {})",
                        report["mode"].as_str().unwrap_or("auto")
                    );
                    for item in report["enabled"].as_array().into_iter().flatten() {
                        let h = item["harness"].as_str().unwrap_or("?");
                        let st = item["status"].as_str().unwrap_or("enabled");
                        let p = item["path"].as_str().unwrap_or("");
                        println!("  ✓ {h:<13} {st} ({p})");
                    }
                    for item in report["already_enabled"].as_array().into_iter().flatten() {
                        let h = item["harness"].as_str().unwrap_or("?");
                        let p = item["path"].as_str().unwrap_or("");
                        println!("  · {h:<13} already enabled ({p})");
                    }
                    for item in report["not_installed"].as_array().into_iter().flatten() {
                        let h = item["harness"].as_str().unwrap_or("?");
                        let msg = item["message"].as_str().unwrap_or("not installed");
                        println!("  ⊘ {h:<13} {msg}");
                    }
                    for item in report["errors"].as_array().into_iter().flatten() {
                        let h = item["harness"].as_str().unwrap_or("?");
                        let err = item["error"].as_str().unwrap_or("failed");
                        eprintln!("  ✗ {h:<13} {err}");
                    }
                }
                if report["ok"].as_bool() == Some(false) {
                    std::process::exit(1);
                }
            }
            TraceAction::Disable { harnesses, all } => {
                let report = lattice_daemon::trace_bridge::disable_harness_traces(&harnesses, all);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("Lattice Tracing Disable");
                    for item in report["disabled"].as_array().into_iter().flatten() {
                        println!(
                            "  ✓ {:<13} disabled",
                            item["harness"].as_str().unwrap_or("?")
                        );
                    }
                    for item in report["already_disabled"].as_array().into_iter().flatten() {
                        println!(
                            "  · {:<13} already disabled",
                            item["harness"].as_str().unwrap_or("?")
                        );
                    }
                    for item in report["errors"].as_array().into_iter().flatten() {
                        eprintln!(
                            "  ✗ {:<13} {}",
                            item["harness"].as_str().unwrap_or("?"),
                            item["error"].as_str().unwrap_or("failed")
                        );
                    }
                }
                if report["ok"].as_bool() == Some(false) {
                    std::process::exit(1);
                }
            }
            TraceAction::Install { target } => {
                let results = lattice_daemon::trace_bridge::install_harness_traces(&target);
                println!("{}", serde_json::to_string_pretty(&json!({ "installed": results }))?);
            }
            TraceAction::Uninstall { target } => {
                let results = lattice_daemon::trace_bridge::uninstall_harness_traces(&target);
                println!("{}", serde_json::to_string_pretty(&json!({ "uninstalled": results }))?);
            }
            TraceAction::Prune {
                days,
                max_spans,
                all,
            } => {
                let mut client = connect_cli_or_seat(&runtime_dir).await?;
                let resp = client
                    .call(
                        "trace.prune",
                        json!({ "retention_days": days, "max_spans": max_spans, "all": all }),
                    )
                    .await?;
                print_rpc_response(&resp)?;
            }
            TraceAction::Forward {
                preset,
                endpoint,
                headers,
                enable,
                disable,
            } => {
                let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                let mut patch = Map::new();
                if let Some(p) = preset {
                    patch.insert("otlp_export_preset".to_string(), json!(p));
                }
                if let Some(ep) = endpoint {
                    patch.insert("otlp_export_endpoint".to_string(), json!(ep));
                }
                if !headers.is_empty() {
                    patch.insert("otlp_export_headers".to_string(), json!(headers.join(",")));
                }
                if disable {
                    patch.insert("otlp_export_enabled".to_string(), json!(false));
                } else if enable || patch.contains_key("otlp_export_endpoint") || patch.contains_key("otlp_export_preset") {
                    patch.insert("otlp_export_enabled".to_string(), json!(true));
                }
                let resp = if patch.is_empty() {
                    client.call("trace.status", json!({})).await?
                } else {
                    client.call("settings.update", Value::Object(patch)).await?
                };
                print_rpc_response(&resp)?;
            }
        },
        Commands::Metrics { bundle, run } => {
            let mut client = connect_cli_or_seat(&runtime_dir).await?;
            let resp = client
                .call(
                    "metrics.summary",
                    json!({ "run_id": run, "bundle_id": bundle }),
                )
                .await?;
            if resp.get("result").is_some() {
                print_rpc_response(&resp)?;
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
                    tier,
                    limit,
                } => {
                    client
                        .call(
                            "memory.list",
                            json!({
                                "scope": scope,
                                "scope_key": scope_key,
                                "kind": kind,
                                "tier": tier,
                                "limit": limit,
                            }),
                        )
                        .await?
                }
                MemoryAction::Search {
                    query,
                    scope,
                    scope_key,
                    kind,
                    tier,
                    skip_cold,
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
                                "tier": tier,
                                "skip_cold": skip_cold,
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
                MemoryAction::Maintain {
                    hot_days,
                    cold_days,
                } => {
                    client
                        .call(
                            "memory.maintain",
                            json!({
                                "hot_to_cold_days": hot_days,
                                "cold_rolloff_days": cold_days,
                            }),
                        )
                        .await?
                }
            };
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
        }
        Commands::Eval { action } => {
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            match action {
                EvalAction::Run {
                    bundle_id,
                    candidate,
                    auto_apply,
                } => {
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
                    print_rpc_response(&resp)?;
                }
                EvalAction::Judge { action } => match action {
                    EvalJudgeAction::Status => {
                        let resp = client.call("eval.judge.status", json!({})).await?;
                        if cli.json {
                            print_rpc_response(&resp)?;
                        } else if let Some(res) = resp.get("result") {
                            let st = &res["status"];
                            println!("LLM-as-Judge Status");
                            println!(
                                "  Configured: {}/{}",
                                st["configured_harness"].as_str().unwrap_or("auto"),
                                st["configured_model"].as_str().unwrap_or("auto")
                            );
                            println!(
                                "  Effective:  {}/{}",
                                st["effective_harness"].as_str().unwrap_or("-"),
                                st["effective_model"].as_str().unwrap_or("-")
                            );
                            if st["fallback_active"].as_bool() == Some(true) {
                                println!(
                                    "  ⚠ Fallback: {}",
                                    st["fallback_reason"].as_str().unwrap_or("active")
                                );
                            } else {
                                println!("  ✓ Status:   available");
                            }
                        } else {
                            print_rpc_response(&resp)?;
                        }
                    }
                    EvalJudgeAction::Models => {
                        let resp = client.call("eval.judge.models", json!({})).await?;
                        if cli.json {
                            print_rpc_response(&resp)?;
                        } else if let Some(arr) =
                            resp.get("result").and_then(|r| r["harnesses"].as_array())
                        {
                            println!("Authenticated Harnesses & Decision Models");
                            for h in arr {
                                let name = h["harness"].as_str().unwrap_or("");
                                let inst = h["installed"].as_bool().unwrap_or(false);
                                let auth = h["authenticated"].as_bool().unwrap_or(false);
                                let src = h["auth_source"].as_str().unwrap_or("");
                                let badge = if inst && auth { "✓" } else { "·" };
                                let mcount = h["models"].as_array().map(|a| a.len()).unwrap_or(0);
                                println!(
                                    "  {badge} {name:<13} auth={auth:<5} ({src}) — {mcount} models"
                                );
                                if inst && auth
                                    && let Some(ms) = h["models"].as_array()
                                {
                                    for m in ms.iter().filter(|m| {
                                        m["recommended_for_judge"].as_bool() == Some(true)
                                    }).take(6) {
                                        println!(
                                            "      • {} [{}]",
                                            m["slug"].as_str().unwrap_or(""),
                                            m["decision_tier"].as_str().unwrap_or("standard")
                                        );
                                    }
                                }
                            }
                        } else {
                            print_rpc_response(&resp)?;
                        }
                    }
                    EvalJudgeAction::Set {
                        harness,
                        model,
                        mode,
                        threshold,
                    } => {
                        let mut body = Map::new();
                        if let Some(h) = harness {
                            body.insert("harness".into(), json!(h));
                        }
                        if let Some(m) = model {
                            body.insert("model".into(), json!(m));
                        }
                        if let Some(dm) = mode {
                            body.insert("decision_mode".into(), json!(dm));
                        }
                        if let Some(th) = threshold {
                            body.insert("pass_threshold".into(), json!(th));
                        }
                        let resp = client.call("eval.judge.set", Value::Object(body)).await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalJudgeAction::Calibrate {
                        score_name,
                        threshold,
                    } => {
                        let resp = client
                            .call(
                                "eval.judge.calibrate",
                                json!({ "score_name": score_name, "pass_threshold": threshold }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Dataset { action } => match action {
                    EvalDatasetAction::Create {
                        name,
                        description,
                        tags,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.create",
                                json!({
                                    "name": name,
                                    "description": description,
                                    "source": "manual",
                                    "tags": tags,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::List => {
                        let resp = client.call("eval.dataset.list", json!({})).await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::Get { dataset_id } => {
                        let resp = client
                            .call("eval.dataset.get", json!({ "dataset_id": dataset_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::Items {
                        dataset_id,
                        version,
                        include_archived,
                        offset,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.items",
                                json!({
                                    "dataset_id": dataset_id,
                                    "version": version,
                                    "include_archived": include_archived,
                                    "offset": offset,
                                    "limit": limit,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::AddItem {
                        dataset_id,
                        input,
                        check,
                        expected,
                        actual,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.add_items",
                                json!({
                                    "dataset_id": dataset_id,
                                    "items": [{
                                        "input": input,
                                        "check": check,
                                        "expected_output": expected,
                                        "actual_output": actual,
                                    }],
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::ItemUpdate {
                        dataset_id,
                        item_id,
                        input,
                        check,
                        expected,
                        actual,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.item.update",
                                json!({
                                    "dataset_id": dataset_id,
                                    "item_id": item_id,
                                    "input": input,
                                    "check": check,
                                    "expected_output": expected,
                                    "actual_output": actual,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::ItemArchive {
                        dataset_id,
                        item_id,
                        unarchive,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.item.archive",
                                json!({
                                    "dataset_id": dataset_id,
                                    "item_id": item_id,
                                    "archived": !unarchive,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::ItemDelete {
                        dataset_id,
                        item_id,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.item.delete",
                                json!({ "dataset_id": dataset_id, "item_id": item_id }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::FromTraces {
                        dataset_id,
                        name,
                        description,
                        harness,
                        seat,
                        query,
                        machines,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.dataset.import_traces",
                                json!({
                                    "dataset_id": dataset_id,
                                    "name": name,
                                    "description": description,
                                    "harness": harness,
                                    "seat_id": seat,
                                    "query": query,
                                    "target_machines": if machines.is_empty() { None } else { Some(machines) },
                                    "limit": limit,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalDatasetAction::Import {
                        path,
                        dataset_id,
                        name,
                        description,
                    } => {
                        let raw = fs::read_to_string(&path)?;
                        let trimmed = raw.trim();
                        let parsed_items: Vec<Value> = if trimmed.starts_with('[') {
                            serde_json::from_str(trimmed)?
                        } else {
                            let mut out = Vec::new();
                            for line in trimmed.lines() {
                                let l = line.trim();
                                if l.is_empty() {
                                    continue;
                                }
                                let v: Value = serde_json::from_str(l)?;
                                out.push(v);
                            }
                            out
                        };
                        let normalized: Vec<Value> = parsed_items
                            .into_iter()
                            .map(|v| {
                                let input = v["input"]
                                    .as_str()
                                    .or_else(|| v["prompt"].as_str())
                                    .or_else(|| v["question"].as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let expected = v["expected_output"]
                                    .as_str()
                                    .or_else(|| v["expected"].as_str())
                                    .or_else(|| v["reference"].as_str())
                                    .map(String::from);
                                let actual = v["actual_output"]
                                    .as_str()
                                    .or_else(|| v["output"].as_str())
                                    .or_else(|| v["response"].as_str())
                                    .map(String::from);
                                let check_val = v["check"]
                                    .as_str()
                                    .or_else(|| v["check_message"].as_str())
                                    .or_else(|| v["pass_criteria"].as_str())
                                    .map(String::from);
                                let ctx = v["reference_context"]
                                    .as_str()
                                    .or_else(|| v["context"].as_str())
                                    .map(String::from);
                                json!({
                                    "input": input,
                                    "check": check_val,
                                    "expected_output": expected,
                                    "actual_output": actual,
                                    "reference_context": ctx,
                                    "trace_id": v.get("trace_id"),
                                    "span_id": v.get("span_id"),
                                    "harness": v.get("harness"),
                                    "model": v.get("model"),
                                    "metadata": v.get("metadata").cloned().unwrap_or_else(|| json!({})),
                                })
                            })
                            .collect();

                        let target_ds_id = if let Some(ds_id) = dataset_id {
                            ds_id
                        } else {
                            let ds_name = name.unwrap_or_else(|| {
                                path.file_stem()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "imported-dataset".to_string())
                            });
                            let created = client
                                .call(
                                    "eval.dataset.create",
                                    json!({
                                        "name": ds_name,
                                        "description": description,
                                        "source": "import",
                                    }),
                                )
                                .await?;
                            created["result"]["dataset"]["dataset_id"]
                                .as_str()
                                .ok_or_else(|| format!("failed to create dataset: {created}"))?
                                .to_string()
                        };

                        let mut total_added = 0usize;
                        let mut last_ds = json!({});
                        for chunk in normalized.chunks(250) {
                            let resp = client
                                .call(
                                    "eval.dataset.add_items",
                                    json!({
                                        "dataset_id": target_ds_id,
                                        "items": chunk,
                                    }),
                                )
                                .await?;
                            total_added += resp["result"]["added"].as_u64().unwrap_or(0) as usize;
                            last_ds = resp["result"]["dataset"].clone();
                        }
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "dataset": last_ds,
                                "imported_items": total_added,
                            }))?
                        );
                    }
                    EvalDatasetAction::Delete { dataset_id } => {
                        let resp = client
                            .call("eval.dataset.delete", json!({ "dataset_id": dataset_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Loop { action } => match action {
                    EvalLoopAction::Start {
                        dataset,
                        dataset_version,
                        run_mode,
                        from_traces,
                        name,
                        harness,
                        seat,
                        query,
                        rubric,
                        mode,
                        threshold,
                        judge_harness,
                        judge_model,
                        subject_harness,
                        subject_model,
                        max_cost,
                        concurrency,
                        max_items,
                        wait,
                    } => {
                        let resp = client
                            .call(
                                "eval.run.start",
                                json!({
                                    "dataset_id": dataset,
                                    "dataset_version": dataset_version,
                                    "run_mode": run_mode,
                                    "from_traces": from_traces,
                                    "name": name,
                                    "harness": harness,
                                    "seat_id": seat,
                                    "query": query,
                                    "check_message": rubric,
                                    "rubric": rubric,
                                    "decision_mode": mode,
                                    "pass_threshold": threshold,
                                    "judge_harness": judge_harness,
                                    "judge_model": judge_model,
                                    "subject_harness": subject_harness,
                                    "subject_model": subject_model,
                                    "max_judge_cost_usd": max_cost,
                                    "concurrency": concurrency,
                                    "max_items": max_items,
                                }),
                            )
                            .await?;
                        if !wait {
                            print_rpc_response(&resp)?;
                        } else {
                            let Some(run_id) = resp["result"]["eval_run"]["eval_run_id"]
                                .as_str()
                                .map(String::from)
                            else {
                                print_rpc_response(&resp)?;
                                return Ok(());
                            };
                            loop {
                                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                                let cur = client
                                    .call("eval.run.get", json!({ "eval_run_id": run_id }))
                                    .await?;
                                let st = cur["result"]["eval_run"]["status"]
                                    .as_str()
                                    .unwrap_or("running");
                                if st != "running" && st != "queued" {
                                    println!("{}", serde_json::to_string_pretty(&cur)?);
                                    break;
                                }
                            }
                        }
                    }
                    EvalLoopAction::List { dataset, limit } => {
                        let resp = client
                            .call(
                                "eval.run.list",
                                json!({ "dataset_id": dataset, "limit": limit }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalLoopAction::Get { eval_run_id } => {
                        let resp = client
                            .call("eval.run.get", json!({ "eval_run_id": eval_run_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalLoopAction::Results {
                        eval_run_id,
                        decision,
                        offset,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.run.results",
                                json!({
                                    "eval_run_id": eval_run_id,
                                    "decision": decision,
                                    "offset": offset,
                                    "limit": limit,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalLoopAction::Cancel { eval_run_id } => {
                        let resp = client
                            .call("eval.run.cancel", json!({ "eval_run_id": eval_run_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalLoopAction::Resume {
                        eval_run_id,
                        concurrency,
                    } => {
                        let resp = client
                            .call(
                                "eval.run.resume",
                                json!({ "eval_run_id": eval_run_id, "concurrency": concurrency }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalLoopAction::Compare {
                        baseline_run_id,
                        candidate_run_id,
                    } => {
                        let resp = client
                            .call(
                                "eval.run.compare",
                                json!({
                                    "baseline_run_id": baseline_run_id,
                                    "candidate_run_id": candidate_run_id,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Target { action } => match action {
                    EvalTargetAction::Create {
                        name,
                        check_message,
                        target_id,
                        scope,
                        harness,
                        seat,
                        model,
                        query,
                        mode,
                        threshold,
                        sampling_rate,
                        flag_on,
                        judge_harness,
                        judge_model,
                        disabled,
                    } => {
                        let resp = client
                            .call(
                                "eval.target.create",
                                json!({
                                    "target_id": target_id,
                                    "name": name,
                                    "enabled": !disabled,
                                    "scope": scope,
                                    "harness_filter": harness,
                                    "seat_filter": seat,
                                    "model_filter": model,
                                    "query_filter": query,
                                    "check_message": check_message,
                                    "decision_mode": mode,
                                    "pass_threshold": threshold,
                                    "sampling_rate": sampling_rate,
                                    "flag_on": flag_on,
                                    "judge_harness": judge_harness,
                                    "judge_model": judge_model,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTargetAction::List { enabled_only } => {
                        let resp = client
                            .call("eval.target.list", json!({ "enabled_only": enabled_only }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTargetAction::Get { target_id } => {
                        let resp = client
                            .call("eval.target.get", json!({ "target_id": target_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTargetAction::Enable { target_id } => {
                        let resp = client
                            .call(
                                "eval.target.toggle",
                                json!({ "target_id": target_id, "enabled": true }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTargetAction::Disable { target_id } => {
                        let resp = client
                            .call(
                                "eval.target.toggle",
                                json!({ "target_id": target_id, "enabled": false }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTargetAction::Delete { target_id } => {
                        let resp = client
                            .call("eval.target.delete", json!({ "target_id": target_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Flag { action } => match action {
                    EvalFlagAction::List {
                        source,
                        target_id,
                        eval_run_id,
                        unacknowledged,
                        offset,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.flag.list",
                                json!({
                                    "source": source,
                                    "target_id": target_id,
                                    "eval_run_id": eval_run_id,
                                    "acknowledged": if unacknowledged { Some(false) } else { None::<bool> },
                                    "offset": offset,
                                    "limit": limit,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalFlagAction::Get { flag_id } => {
                        let resp = client
                            .call("eval.flag.get", json!({ "flag_id": flag_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalFlagAction::Resolve {
                        flag_id,
                        note,
                        reopen,
                    } => {
                        let resp = client
                            .call(
                                "eval.flag.resolve",
                                json!({
                                    "flag_id": flag_id,
                                    "acknowledged": !reopen,
                                    "resolution_note": note,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalFlagAction::Delete { flag_id } => {
                        let resp = client
                            .call("eval.flag.delete", json!({ "flag_id": flag_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalFlagAction::ToDataset {
                        flag_ids,
                        target_id,
                        eval_run_id,
                        dataset_id,
                        name,
                    } => {
                        let resp = client
                            .call(
                                "eval.flag.to_dataset",
                                json!({
                                    "flag_ids": if flag_ids.is_empty() { None } else { Some(flag_ids) },
                                    "target_id": target_id,
                                    "eval_run_id": eval_run_id,
                                    "dataset_id": dataset_id,
                                    "name": name,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::ScoreConfig { action } => match action {
                    EvalScoreConfigAction::Create {
                        name,
                        data_type,
                        min,
                        max,
                        description,
                    } => {
                        let resp = client
                            .call(
                                "eval.score_config.create",
                                json!({
                                    "name": name,
                                    "data_type": data_type,
                                    "min_value": min,
                                    "max_value": max,
                                    "description": description,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalScoreConfigAction::List { include_archived } => {
                        let resp = client
                            .call(
                                "eval.score_config.list",
                                json!({ "include_archived": include_archived }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalScoreConfigAction::Archive {
                        config_id,
                        unarchive,
                    } => {
                        let resp = client
                            .call(
                                "eval.score_config.archive",
                                json!({ "config_id": config_id, "archived": !unarchive }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Score { action } => match action {
                    EvalScoreAction::Upsert {
                        name,
                        trace_id,
                        span_id,
                        session_id,
                        run_id,
                        item_id,
                        value,
                        string_value,
                        data_type,
                        source,
                        config_id,
                        comment,
                    } => {
                        let resp = client
                            .call(
                                "eval.score.upsert",
                                json!({
                                    "name": name,
                                    "trace_id": trace_id,
                                    "span_id": span_id,
                                    "session_id": session_id,
                                    "dataset_run_id": run_id,
                                    "dataset_run_item_id": item_id,
                                    "value": value,
                                    "string_value": string_value,
                                    "data_type": data_type,
                                    "source": source,
                                    "config_id": config_id,
                                    "comment": comment,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalScoreAction::List {
                        trace_id,
                        run_id,
                        machine_id,
                        name,
                        source,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.score.list",
                                json!({
                                    "trace_id": trace_id,
                                    "dataset_run_id": run_id,
                                    "machine_id": machine_id,
                                    "name": name,
                                    "source": source,
                                    "limit": limit,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalScoreAction::Delete { score_id } => {
                        let resp = client
                            .call("eval.score.delete", json!({ "score_id": score_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalScoreAction::Stats {
                        trace_id,
                        run_id,
                        name,
                    } => {
                        let resp = client
                            .call(
                                "eval.score.stats",
                                json!({
                                    "trace_id": trace_id,
                                    "dataset_run_id": run_id,
                                    "name": name,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Template { action } => match action {
                    EvalTemplateAction::Create {
                        name,
                        kind,
                        prompt,
                        score_config_id,
                    } => {
                        let resp = client
                            .call(
                                "eval.template.create",
                                json!({
                                    "name": name,
                                    "kind": kind,
                                    "prompt": prompt,
                                    "score_config_id": score_config_id,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTemplateAction::List { name, kind } => {
                        let resp = client
                            .call("eval.template.list", json!({ "name": name, "kind": kind }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalTemplateAction::Get { template_id } => {
                        let resp = client
                            .call("eval.template.get", json!({ "template_id": template_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Job { action } => match action {
                    EvalJobAction::Create {
                        name,
                        check_message,
                        template_id,
                        harness,
                        seat,
                        sampling,
                        delay_ms,
                        queue_id_on_flag,
                        inactive,
                    } => {
                        let resp = client
                            .call(
                                "eval.job.create",
                                json!({
                                    "name": name,
                                    "check_message": check_message,
                                    "template_id": template_id,
                                    "filter": {
                                        "harness": harness,
                                        "seat_id": seat,
                                    },
                                    "sampling": sampling,
                                    "delay_ms": delay_ms,
                                    "queue_id_on_flag": queue_id_on_flag,
                                    "status": if inactive { "INACTIVE" } else { "ACTIVE" },
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalJobAction::List { active_only } => {
                        let resp = client
                            .call("eval.job.list", json!({ "active_only": active_only }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalJobAction::Delete { job_id } => {
                        let resp = client
                            .call("eval.job.delete", json!({ "job_id": job_id }))
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalJobAction::Executions {
                        job_id,
                        status,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.job.executions",
                                json!({ "job_id": job_id, "status": status, "limit": limit }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                EvalAction::Queue { action } => match action {
                    EvalQueueAction::Create { name, description } => {
                        let resp = client
                            .call(
                                "eval.queue.create",
                                json!({ "name": name, "description": description }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalQueueAction::List => {
                        let resp = client.call("eval.queue.list", json!({})).await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalQueueAction::Enqueue {
                        queue_id,
                        object_id,
                        object_type,
                    } => {
                        let resp = client
                            .call(
                                "eval.queue.enqueue",
                                json!({
                                    "queue_id": queue_id,
                                    "object_type": object_type,
                                    "object_id": object_id,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalQueueAction::Items {
                        queue_id,
                        status,
                        limit,
                    } => {
                        let resp = client
                            .call(
                                "eval.queue.items",
                                json!({ "queue_id": queue_id, "status": status, "limit": limit }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                    EvalQueueAction::Complete {
                        queue_id,
                        queue_item_id,
                        promote_to_dataset,
                    } => {
                        let resp = client
                            .call(
                                "eval.queue.complete",
                                json!({
                                    "queue_id": queue_id,
                                    "queue_item_id": queue_item_id,
                                    "promote_to_dataset_id": promote_to_dataset,
                                }),
                            )
                            .await?;
                        print_rpc_response(&resp)?;
                    }
                },
            }
        }
        Commands::Queue { action } => {
            let remote_machine = cli
                .machine
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
                .map(String::from);
            let web_port = cli.web_port;
            let default_worker = std::env::var("LATTICE_SEAT_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("LATTICE_WORKER_ID")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_else(|| {
                    let host = lattice_core::system_hostname()
                        .unwrap_or_else(|| "local".to_string());
                    format!("cli-{host}")
                });

            match action {
                QueueAction::Create {
                    name,
                    description,
                    max_attempts,
                    visibility_timeout_ms,
                    backoff_base_ms,
                    backoff_max_ms,
                    max_depth,
                    ttl_ms,
                    completed_retention_ms,
                    idempotency_ttl_ms,
                    dlq,
                    dlq_alert,
                    namespace,
                    control_only,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.create",
                        json!({
                            "name": name,
                            "description": description,
                            "default_max_attempts": max_attempts,
                            "default_visibility_timeout_ms": visibility_timeout_ms,
                            "backoff_base_ms": backoff_base_ms,
                            "backoff_max_ms": backoff_max_ms,
                            "max_depth": max_depth,
                            "default_ttl_ms": ttl_ms,
                            "completed_retention_ms": completed_retention_ms,
                            "idempotency_ttl_ms": idempotency_ttl_ms,
                            "dead_letter_queue": dlq,
                            "dlq_alert_target": dlq_alert,
                            "namespace": namespace,
                            "control_only": if control_only { Some(true) } else { None },
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::List => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.list",
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Overview {
                    machines,
                    timeout_ms,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.overview",
                        json!({
                            "target_machines": if machines.is_empty() { None } else { Some(machines) },
                            "timeout_ms": timeout_ms,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Stats { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.stats",
                        json!({ "queue": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Pause { name, lane } => {
                    let mut params = json!({ "queue": name });
                    if let Some(l) = lane
                        && let Some(obj) = params.as_object_mut()
                    {
                        obj.insert("lane".into(), json!(l));
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.pause",
                        params,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Resume { name, lane } => {
                    let mut params = json!({ "queue": name });
                    if let Some(l) = lane
                        && let Some(obj) = params.as_object_mut()
                    {
                        obj.insert("lane".into(), json!(l));
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.resume",
                        params,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Purge { name, status } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.purge",
                        json!({ "queue": name, "status": status }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Delete { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.delete",
                        json!({ "queue": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Push {
                    queue,
                    payload_pos,
                    lane,
                    job_type,
                    payload,
                    payload_file,
                    priority,
                    delay_ms,
                    max_attempts,
                    idempotency_key,
                    ttl_ms,
                    target_machine,
                } => {
                    let raw_payload = if let Some(fp) = payload_file {
                        fs::read_to_string(fp)?
                    } else if let Some(p) = payload.or(payload_pos) {
                        p
                    } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        let mut buf = String::new();
                        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf);
                        buf
                    } else {
                        "{}".to_string()
                    };
                    let parsed_payload: Value = if raw_payload.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&raw_payload)
                            .unwrap_or_else(|_| Value::String(raw_payload))
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.push",
                        json!({
                            "queue": queue,
                            "lane": lane,
                            "job_type": job_type,
                            "payload": parsed_payload,
                            "priority": priority,
                            "delay_ms": delay_ms,
                            "ttl_ms": ttl_ms,
                            "max_attempts": max_attempts,
                            "idempotency_key": idempotency_key,
                            "target_machine": target_machine,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Pull {
                    queue,
                    lanes,
                    strategy,
                    limit,
                    worker,
                    lease_ms,
                    wait_ms,
                } => {
                    let clean_lanes: Vec<String> = lanes
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let mut pull_params = json!({
                        "queue": queue,
                        "limit": limit,
                        "worker": worker.unwrap_or(default_worker),
                        "lease_ms": lease_ms,
                        "wait_ms": wait_ms,
                        "strategy": strategy,
                    });
                    if !clean_lanes.is_empty()
                        && let Some(obj) = pull_params.as_object_mut()
                    {
                        obj.insert("lanes".into(), json!(clean_lanes));
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.pull",
                        pull_params,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Heartbeat {
                    job_id,
                    queue,
                    worker,
                    extend_ms,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.heartbeat",
                        json!({
                            "job_id": job_id,
                            "queue": queue,
                            "worker": worker.unwrap_or(default_worker),
                            "extend_ms": extend_ms,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Ack {
                    job_id,
                    queue,
                    worker,
                    result,
                } => {
                    let parsed_res = result.map(|r| {
                        serde_json::from_str::<Value>(&r).unwrap_or_else(|_| Value::String(r))
                    });
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.ack",
                        json!({
                            "job_id": job_id,
                            "queue": queue,
                            "worker": worker.unwrap_or(default_worker),
                            "result": parsed_res,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Nack {
                    job_id,
                    queue,
                    worker,
                    error,
                    retry_delay_ms,
                    dead,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.nack",
                        json!({
                            "job_id": job_id,
                            "queue": queue,
                            "worker": worker.unwrap_or(default_worker),
                            "error": error,
                            "retry_delay_ms": retry_delay_ms,
                            "dead": dead,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Jobs {
                    queue,
                    status,
                    lane,
                    offset,
                    limit,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.job.list",
                        json!({
                            "queue": queue,
                            "status": status,
                            "lane": lane,
                            "offset": offset,
                            "limit": limit,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Job { job_id, queue } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "queue.job.get",
                        json!({ "job_id": job_id, "queue": queue }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                QueueAction::Dlq { action } => match action {
                    QueueDlqAction::List {
                        queue,
                        offset,
                        limit,
                    } => {
                        let resp = call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "queue.dlq.list",
                            json!({ "queue": queue, "offset": offset, "limit": limit }),
                        )
                        .await?;
                        print_rpc_response(&resp)?;
                    }
                    QueueDlqAction::Replay { queue, job_id } => {
                        let resp = call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "queue.dlq.replay",
                            json!({ "queue": queue, "job_id": job_id }),
                        )
                        .await?;
                        print_rpc_response(&resp)?;
                    }
                },
                QueueAction::Work {
                    queue,
                    extra_queues,
                    lanes,
                    strategy,
                    exec_cmd,
                    to_agent,
                    to_adapter,
                    to_queue,
                    prompt_template,
                    from_machine,
                    concurrency,
                    worker,
                    lease_ms,
                    wait_ms,
                    once,
                } => {
                    if exec_cmd.is_none()
                        && to_agent.is_none()
                        && to_adapter.is_none()
                        && to_queue.is_none()
                    {
                        return Err(
                            "queue work requires one of --exec <cmd>, --to-agent <seat>, --to-adapter <name>, or --to-queue <queue>"
                                .into(),
                        );
                    }
                    let mut queues: Vec<String> = Vec::new();
                    for raw_q in queue.into_iter().chain(extra_queues.into_iter()) {
                        let t = raw_q.trim();
                        if !t.is_empty() && !queues.iter().any(|x| x == t) {
                            queues.push(t.to_string());
                        }
                    }
                    if queues.is_empty() {
                        return Err(
                            "queue work requires at least one queue name (positional or --queue <name>)"
                                .into(),
                        );
                    }
                    let mut clean_lanes: Vec<String> = Vec::new();
                    for raw_l in lanes {
                        let t = raw_l.trim();
                        if !t.is_empty() && !clean_lanes.iter().any(|x| x == t) {
                            clean_lanes.push(t.to_string());
                        }
                    }

                    let worker_id = worker.unwrap_or(default_worker);
                    let source_machine = from_machine
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
                        .map(String::from)
                        .or_else(|| remote_machine.clone());
                    let max_conc = concurrency.clamp(1, 32);
                    let hb_interval = std::time::Duration::from_millis((lease_ms / 2).max(1_000));
                    let mut queue_cursor: usize = 0;

                    loop {
                        let mut jobs: Vec<Value> = Vec::new();
                        if queues.len() == 1 {
                            let mut pull_params = json!({
                                "queue": queues[0],
                                "limit": max_conc,
                                "worker": worker_id,
                                "lease_ms": lease_ms,
                                "wait_ms": wait_ms,
                                "strategy": strategy,
                            });
                            if !clean_lanes.is_empty()
                                && let Some(obj) = pull_params.as_object_mut()
                            {
                                obj.insert("lanes".into(), json!(clean_lanes));
                            }
                            let pull_resp = call_daemon_or_remote_rpc(
                                &runtime_dir,
                                source_machine.as_deref(),
                                web_port,
                                "queue.pull",
                                pull_params,
                            )
                            .await?;
                            jobs = pull_resp["result"]["jobs"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                        } else {
                            let q_count = queues.len();
                            for offset in 0..q_count {
                                if jobs.len() >= max_conc {
                                    break;
                                }
                                let idx = (queue_cursor + offset) % q_count;
                                let remaining = max_conc - jobs.len();
                                let mut pull_params = json!({
                                    "queue": queues[idx],
                                    "limit": remaining,
                                    "worker": worker_id,
                                    "lease_ms": lease_ms,
                                    "wait_ms": 0,
                                    "strategy": strategy,
                                });
                                if !clean_lanes.is_empty()
                                    && let Some(obj) = pull_params.as_object_mut()
                                {
                                    obj.insert("lanes".into(), json!(clean_lanes));
                                }
                                let pull_resp = call_daemon_or_remote_rpc(
                                    &runtime_dir,
                                    source_machine.as_deref(),
                                    web_port,
                                    "queue.pull",
                                    pull_params,
                                )
                                .await?;
                                if let Some(arr) = pull_resp["result"]["jobs"].as_array() {
                                    jobs.extend(arr.iter().cloned());
                                }
                            }
                            if strategy.eq_ignore_ascii_case("round_robin")
                                || strategy.eq_ignore_ascii_case("round-robin")
                            {
                                queue_cursor = (queue_cursor + 1) % q_count;
                            }
                        }

                        if jobs.is_empty() {
                            if once {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&json!({ "processed": 0 }))?
                                );
                                break;
                            }
                            if queues.len() > 1 {
                                let sleep_ms = if wait_ms == 0 {
                                    250
                                } else {
                                    wait_ms.clamp(100, 1_000)
                                };
                                tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
                            }
                            continue;
                        }

                        let mut join_set = tokio::task::JoinSet::new();
                        for job in jobs {
                            let rt_dir = runtime_dir.clone();
                            let src_mach = source_machine.clone();
                            let dst_mach = remote_machine.clone();
                            let q_name = job["queue"]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| queues[0].clone());
                            let w_id = worker_id.clone();
                            let exec_c = exec_cmd.clone();
                            let agent_t = to_agent.clone();
                            let adapter_t = to_adapter.clone();
                            let queue_t = to_queue.clone();
                            let prompt_tpl = prompt_template.clone();

                            join_set.spawn(async move {
                                let jid = job["job_id"].as_str().unwrap_or("").to_string();
                                let jtype = job["job_type"].as_str().unwrap_or("default").to_string();
                                let jlane = job["lane"].as_str().unwrap_or("default").to_string();
                                let attempts = job["attempts"].as_u64().unwrap_or(1);

                                // Automatic background queue.heartbeat task so long-running jobs never lose lease
                                let hb_rt = rt_dir.clone();
                                let hb_mach = src_mach.clone();
                                let hb_q = q_name.clone();
                                let hb_jid = jid.clone();
                                let hb_w = w_id.clone();
                                let hb_handle = tokio::spawn(async move {
                                    let mut ticker = tokio::time::interval(hb_interval);
                                    ticker.tick().await; // skip immediate tick
                                    loop {
                                        ticker.tick().await;
                                        let _ = call_daemon_or_remote_rpc(
                                            &hb_rt,
                                            hb_mach.as_deref(),
                                            web_port,
                                            "queue.heartbeat",
                                            json!({
                                                "job_id": hb_jid,
                                                "queue": hb_q,
                                                "worker": hb_w,
                                                "extend_ms": lease_ms,
                                            }),
                                        )
                                        .await;
                                    }
                                });

                                let outcome: Result<Value, String> = async {
                                    if let Some(ref cmd) = exec_c {
                                        let mut child = tokio::process::Command::new(
                                            lattice_core::default_bash_path(),
                                        )
                                            .args(["-lc", cmd])
                                            .env_remove("LATTICE_VAULT_MASTER_KEY")
                                            .env_remove("LATTICE_CONTROL_TOKEN")
                                            .env_remove("LATTICE_SEAT_TOKEN")
                                            .env_remove("LATTICE_TAILCAT_SEED")
                                            .env_remove("LATTICE_TAILCAT_PRIVATE_KEY")
                                            .env_remove("LATTICE_TAILCAT_PSK")
                                            .env_remove("LATTICE_TAILCAT_KEY_FILE")
                                            .env_remove("LATTICE_EVAL_ALLOW_SANDBOX")
                                            .env("LATTICE_JOB_ID", &jid)
                                            .env("LATTICE_QUEUE", &q_name)
                                            .env("LATTICE_JOB_LANE", &jlane)
                                            .env("LATTICE_JOB_TYPE", &jtype)
                                            .env("LATTICE_JOB_ATTEMPT", attempts.to_string())
                                            .stdin(std::process::Stdio::piped())
                                            .stdout(std::process::Stdio::piped())
                                            .stderr(std::process::Stdio::piped())
                                            .spawn()
                                            .map_err(|e| format!("failed to spawn worker command: {e}"))?;
                                        if let Some(mut stdin) = child.stdin.take() {
                                            use tokio::io::AsyncWriteExt;
                                            let job_str = serde_json::to_string(&job)
                                                .map_err(|e| format!("serialize job failed: {e}"))?;
                                            let _ = stdin.write_all(job_str.as_bytes()).await;
                                            let _ = stdin.shutdown().await;
                                        }
                                        let output = child
                                            .wait_with_output()
                                            .await
                                            .map_err(|e| format!("worker command wait failed: {e}"))?;
                                        let stdout_raw =
                                            String::from_utf8_lossy(&output.stdout).trim().to_string();
                                        let stderr_raw =
                                            String::from_utf8_lossy(&output.stderr).trim().to_string();
                                        let stdout: String = stdout_raw.chars().take(512 * 1024).collect();
                                        let stderr: String = stderr_raw.chars().take(4096).collect();
                                        if output.status.success() {
                                            let res_val = if stdout.is_empty() {
                                                json!({ "ok": true })
                                            } else {
                                                serde_json::from_str::<Value>(&stdout)
                                                    .unwrap_or_else(|_| Value::String(stdout))
                                            };
                                            Ok(res_val)
                                        } else {
                                            let err_msg = if !stderr.is_empty() {
                                                stderr
                                            } else if !stdout.is_empty() {
                                                stdout.chars().take(4096).collect()
                                            } else {
                                                format!(
                                                    "worker command exited {:?}",
                                                    output.status.code()
                                                )
                                            };
                                            Err(err_msg)
                                        }
                                    } else if let Some(ref seat) = agent_t {
                                        let payload = job.get("payload").cloned().unwrap_or_else(|| json!({}));
                                        let body_text = if let Some(ref tpl) = prompt_tpl {
                                            render_simple_template(tpl, &payload, &job)
                                        } else if let Some(s) = payload.as_str() {
                                            s.to_string()
                                        } else {
                                            serde_json::to_string(&payload).unwrap_or_default()
                                        };
                                        let resp = call_daemon_or_remote_rpc(
                                            &rt_dir,
                                            dst_mach.as_deref(),
                                            web_port,
                                            "msg.send",
                                            json!({
                                                "to_seat": seat,
                                                "from_seat": format!("queue-worker:{q_name}"),
                                                "correlation_id": jid,
                                                "text": body_text,
                                                "payload": payload,
                                                "deliver_when_idle": true,
                                            }),
                                        )
                                        .await
                                        .map_err(|e| e.to_string())?;
                                        if let Some(err) = resp.get("error") {
                                            Err(err.to_string())
                                        } else {
                                            Ok(resp.get("result").cloned().unwrap_or(resp))
                                        }
                                    } else if let Some(ref adapter_name) = adapter_t {
                                        let payload = job.get("payload").cloned().unwrap_or_else(|| json!({}));
                                        let resp = call_daemon_or_remote_rpc(
                                            &rt_dir,
                                            dst_mach.as_deref(),
                                            web_port,
                                            "adapter.invoke",
                                            json!({
                                                "name": adapter_name,
                                                "body": payload,
                                            }),
                                        )
                                        .await
                                        .map_err(|e| e.to_string())?;
                                        if let Some(err) = resp.get("error") {
                                            Err(err.to_string())
                                        } else {
                                            Ok(resp.get("result").cloned().unwrap_or(resp))
                                        }
                                    } else if let Some(ref tq) = queue_t {
                                        let payload = job.get("payload").cloned().unwrap_or_else(|| json!({}));
                                        let (target_mach_opt, target_q_name) = split_peer_queue_target(tq);
                                        let resp = call_daemon_or_remote_rpc(
                                            &rt_dir,
                                            dst_mach.as_deref(),
                                            web_port,
                                            "queue.push",
                                            json!({
                                                "queue": target_q_name,
                                                "target_machine": target_mach_opt,
                                                "job_type": jtype,
                                                "payload": payload,
                                                "idempotency_key": format!("fwd:{q_name}:{jid}"),
                                            }),
                                        )
                                        .await
                                        .map_err(|e| e.to_string())?;
                                        if let Some(err) = resp.get("error") {
                                            Err(err.to_string())
                                        } else {
                                            Ok(resp.get("result").cloned().unwrap_or(resp))
                                        }
                                    } else {
                                        Err("no worker target configured".to_string())
                                    }
                                }
                                .await;

                                hb_handle.abort();

                                match outcome {
                                    Ok(res_val) => call_daemon_or_remote_rpc(
                                        &rt_dir,
                                        src_mach.as_deref(),
                                        web_port,
                                        "queue.ack",
                                        json!({
                                            "job_id": jid,
                                            "queue": q_name,
                                            "worker": w_id,
                                            "result": res_val,
                                        }),
                                    )
                                    .await
                                    .map_err(|e| e.to_string()),
                                    Err(err_msg) => call_daemon_or_remote_rpc(
                                        &rt_dir,
                                        src_mach.as_deref(),
                                        web_port,
                                        "queue.nack",
                                        json!({
                                            "job_id": jid,
                                            "queue": q_name,
                                            "worker": w_id,
                                            "error": err_msg,
                                        }),
                                    )
                                    .await
                                    .map_err(|e| e.to_string()),
                                }
                            });
                        }

                        while let Some(joined) = join_set.join_next().await {
                            match joined {
                                Ok(Ok(resp)) => {
                                    println!("{}", serde_json::to_string_pretty(&resp)?);
                                    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                                        eprintln!(
                                            "worker ack/nack rpc error: {}",
                                            err["message"].as_str().unwrap_or("rpc error")
                                        );
                                    }
                                }
                                Ok(Err(e)) => {
                                    eprintln!("worker job error: {e}");
                                }
                                Err(e) => {
                                    eprintln!("worker task join error: {e}");
                                }
                            }
                        }

                        if once {
                            break;
                        }
                    }
                }
            }
        }
        Commands::Vault { action } => {
            let remote_machine = cli
                .machine
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
                .map(String::from);
            let web_port = cli.web_port;
            match action {
                VaultAction::Set {
                    name,
                    kind,
                    value,
                    file,
                    env_var,
                    description,
                } => {
                    let mut raw_bytes: Vec<u8> = if let Some(fp) = file {
                        fs::read(fp)?
                    } else if let Some(ev) = env_var {
                        std::env::var(&ev)
                            .map_err(|_| format!("environment variable '{ev}' is not set"))?
                            .into_bytes()
                    } else if let Some(v) = value {
                        v.into_bytes()
                    } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        let mut buf = Vec::new();
                        std::io::Read::take(std::io::stdin(), 1024 * 1024 + 1)
                            .read_to_end(&mut buf)?;
                        if buf.len() > 1024 * 1024 {
                            return Err("vault secret from stdin exceeds 1 MiB limit".into());
                        }
                        // Trim single trailing newline from `echo ... | lattice vault set` for non-PEM kinds
                        if !matches!(kind.as_str(), "ca_cert" | "client_cert" | "client_key")
                            && buf.ends_with(b"\n")
                        {
                            buf.pop();
                            if buf.ends_with(b"\r") {
                                buf.pop();
                            }
                        }
                        buf
                    } else {
                        return Err(
                            "provide secret via --file <path>, --env <VAR>, --value <str>, or piped stdin"
                                .into(),
                        );
                    };
                    let b64 = tui_clipboard::base64_encode(&raw_bytes);
                    raw_bytes.fill(0);
                    drop(raw_bytes);
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "vault.set",
                        json!({
                            "name": name,
                            "kind": kind,
                            "description": description,
                            "value_b64": b64,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                VaultAction::List => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "vault.list",
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                VaultAction::Meta { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "vault.meta",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                VaultAction::Delete { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "vault.delete",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                VaultAction::Overview {
                    machines,
                    timeout_ms,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "vault.overview",
                        json!({
                            "target_machines": if machines.is_empty() { None } else { Some(machines) },
                            "timeout_ms": timeout_ms,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
            }
        }
        Commands::Adapter { action } => {
            let remote_machine = cli
                .machine
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
                .map(String::from);
            let web_port = cli.web_port;
            let parse_kv_map = |pairs: Vec<String>| -> Result<Map<String, Value>, String> {
                let mut m = Map::new();
                for pair in pairs {
                    let Some((k, v)) = pair.split_once('=') else {
                        return Err(format!("expected KEY=VALUE, got '{pair}'"));
                    };
                    m.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
                }
                Ok(m)
            };
            match action {
                ApiAdapterAction::Create {
                    name,
                    url,
                    protocol,
                    method,
                    description,
                    auth_kind,
                    auth_secret,
                    auth_header,
                    auth_prefix,
                    auth_user,
                    headers,
                    secret_headers,
                    ca_cert,
                    client_cert,
                    client_key,
                    content_type,
                    graphql_query,
                    graphql_operation,
                    response_schema,
                    extract_path,
                    split_array,
                    queue,
                    job_type,
                    idempotency_field,
                    priority,
                    timeout_ms,
                    proto_fields,
                    pagination_json,
                    retry_json,
                    redirect_json,
                    filter_json,
                    transform_json,
                    routes_json,
                    route_match_mode,
                    allow_adapter_invoke,
                    target_machine,
                    allow_insecure_http,
                } => {
                    let hdr_map = parse_kv_map(headers)?;
                    let sec_hdr_map = parse_kv_map(secret_headers)?;
                    let mut proto_map = Map::new();
                    for pair in proto_fields {
                        let Some((tag_s, field_name)) = pair.split_once('=') else {
                            return Err(format!(
                                "invalid --proto-field '{pair}': expected tag=name (e.g. 1=id)"
                            )
                            .into());
                        };
                        let tag: u32 = tag_s.trim().parse().map_err(|_| {
                            format!("invalid protobuf field tag '{tag_s}' in --proto-field '{pair}'")
                        })?;
                        let fname = field_name.trim();
                        if fname.is_empty() {
                            return Err(format!("empty field name in --proto-field '{pair}'").into());
                        }
                        proto_map.insert(tag.to_string(), Value::String(fname.to_string()));
                    }
                    let gql_q = match graphql_query {
                        Some(ref s) if s.starts_with('@') => {
                            Some(fs::read_to_string(&s[1..])?)
                        }
                        other => other,
                    };
                    let schema_val: Option<Value> = match response_schema {
                        Some(ref s) if s.starts_with('@') => {
                            Some(serde_json::from_str(&fs::read_to_string(&s[1..])?)?)
                        }
                        Some(s) => Some(serde_json::from_str(&s)?),
                        None => None,
                    };
                    let parse_opt_json = |label: &str, raw: Option<String>| -> Result<Option<Value>, Box<dyn std::error::Error>> {
                        match raw {
                            Some(s) => {
                                let v: Value = serde_json::from_str(&s)
                                    .map_err(|e| format!("invalid {label}: {e}"))?;
                                Ok(Some(v))
                            }
                            None => Ok(None),
                        }
                    };
                    let pagination_val = parse_opt_json("--pagination-json", pagination_json)?;
                    let retry_val = parse_opt_json("--retry-json", retry_json)?;
                    let redirect_val = parse_opt_json("--redirect-json", redirect_json)?;
                    let filter_val = parse_opt_json("--filter-json", filter_json)?;
                    let transform_val = parse_opt_json("--transform-json", transform_json)?;
                    let routes_val = parse_opt_json("--routes-json", routes_json)?;

                    let mut payload = json!({
                        "name": name,
                        "description": description,
                        "protocol": protocol,
                        "method": method,
                        "url": url,
                        "headers": Value::Object(hdr_map),
                        "header_secrets": Value::Object(sec_hdr_map),
                        "auth": {
                            "kind": auth_kind,
                            "secret_name": auth_secret,
                            "header_name": auth_header,
                            "prefix": auth_prefix,
                            "username": auth_user,
                        },
                        "tls": {
                            "ca_cert_secret": ca_cert,
                            "client_cert_secret": client_cert,
                            "client_key_secret": client_key,
                        },
                        "proto_fields": Value::Object(proto_map),
                        "pagination": pagination_val,
                        "retry": retry_val,
                        "redirect": redirect_val,
                        "content_type": content_type,
                        "graphql_query": gql_q,
                        "graphql_operation": graphql_operation,
                        "response_schema": schema_val,
                        "extract_path": extract_path,
                        "split_array": split_array,
                        "filter": filter_val,
                        "transform": transform_val,
                        "target_queue": queue,
                        "job_type": job_type,
                        "idempotency_field": idempotency_field,
                        "priority": priority,
                        "allow_adapter_invoke": allow_adapter_invoke,
                        "target_machine": target_machine,
                        "timeout_ms": timeout_ms,
                        "allow_insecure_http": allow_insecure_http,
                    });
                    if let Some(obj) = payload.as_object_mut() {
                        if let Some(rv) = routes_val {
                            obj.insert("routes".to_string(), rv);
                        }
                        if let Some(rmm) = route_match_mode {
                            obj.insert("route_match_mode".to_string(), json!(rmm));
                        }
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.create",
                        payload,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::List => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.list",
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::Get { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.get",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::Delete { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.delete",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::Overview {
                    machines,
                    timeout_ms,
                } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.overview",
                        json!({
                            "target_machines": if machines.is_empty() { None } else { Some(machines) },
                            "timeout_ms": timeout_ms,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::Call {
                    name,
                    vars,
                    body,
                    body_file,
                    body_b64,
                    queue,
                    no_enqueue,
                    use_cursor,
                    cursor_scope,
                } => {
                    let var_map = parse_kv_map(vars)?;
                    let body_val: Option<Value> = if let Some(fp) = body_file {
                        let raw = fs::read_to_string(fp)?;
                        Some(serde_json::from_str(&raw).unwrap_or(Value::String(raw)))
                    } else if let Some(b) = body {
                        Some(serde_json::from_str(&b).unwrap_or(Value::String(b)))
                    } else {
                        None
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "adapter.invoke",
                        json!({
                            "name": name,
                            "vars": Value::Object(var_map),
                            "body": body_val,
                            "body_b64": body_b64,
                            "target_queue": queue,
                            "skip_enqueue": no_enqueue,
                            "use_cursor": use_cursor,
                            "cursor_scope": cursor_scope,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                ApiAdapterAction::Cursor { action } => match action {
                    ApiAdapterCursorAction::Get { name, scope } => {
                        let resp = call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "adapter.cursor.get",
                            json!({ "name": name, "scope": scope }),
                        )
                        .await?;
                        print_rpc_response(&resp)?;
                    }
                    ApiAdapterCursorAction::Reset { name, scope } => {
                        let resp = call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "adapter.cursor.reset",
                            json!({ "name": name, "scope": scope }),
                        )
                        .await?;
                        print_rpc_response(&resp)?;
                    }
                },
            }
        }
        Commands::Loop { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                LoopAction::Create {
                    name,
                    kind,
                    queue,
                    lanes,
                    lane_strategy,
                    source_machine,
                    adapter,
                    watch_paths,
                    patterns,
                    target_seat,
                    target_machine,
                    interval_ms,
                    cron,
                    idle_grace_ms,
                    max_ticks,
                    concurrency,
                    rate_limit_per_min,
                    lease_ms,
                    emit_initial,
                    filter_json,
                    transform_json,
                    routes_json,
                    route_match_mode,
                    action_kind,
                    action_seat,
                    action_harness,
                    action_model,
                    action_prompt,
                    action_adapter,
                    action_queue,
                    action_machine,
                    action_bundle,
                    output_queue,
                    action_json,
                    disabled,
                    description,
                } => {
                    let filter_val: Option<Value> = match filter_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --filter-json: {e}"))?,
                        ),
                        None => None,
                    };
                    let transform_val: Option<Value> = match transform_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --transform-json: {e}"))?,
                        ),
                        None => None,
                    };
                    let routes_val: Option<Value> = match routes_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --routes-json: {e}"))?,
                        ),
                        None => None,
                    };

                    let mut source_extra = Map::new();
                    let clean_lanes: Vec<String> = lanes
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !clean_lanes.is_empty() {
                        source_extra.insert("lanes".to_string(), json!(clean_lanes));
                    }
                    if let Some(ls) = lane_strategy
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        source_extra.insert("lane_strategy".to_string(), json!(ls));
                    }
                    if let Some(sm) = source_machine {
                        source_extra.insert("source_machine".to_string(), json!(sm));
                    }
                    if let Some(tm) = target_machine {
                        source_extra.insert("target_machine".to_string(), json!(tm));
                    }
                    if let Some(lm) = lease_ms {
                        source_extra.insert("lease_ms".to_string(), json!(lm));
                    }
                    if let Some(ig) = idle_grace_ms {
                        source_extra.insert("idle_grace_ms".to_string(), json!(ig));
                    }
                    if emit_initial {
                        source_extra.insert("emit_initial".to_string(), json!(true));
                    }

                    let source_obj = json!({
                        "queue": queue,
                        "adapter": adapter,
                        "watch_paths": watch_paths,
                        "watch_globs": patterns,
                        "watch_target": target_seat,
                        "filter": filter_val,
                        "transform": transform_val,
                        "extra": Value::Object(source_extra),
                    });

                    let mut action_map: Map<String, Value> = if let Some(ref aj) = action_json {
                        let parsed: Value = serde_json::from_str(aj)
                            .map_err(|e| format!("invalid --action-json: {e}"))?;
                        parsed
                            .as_object()
                            .cloned()
                            .ok_or("--action-json must be a JSON object")?
                    } else {
                        Map::new()
                    };

                    if let Some(ak) = action_kind {
                        let norm = match ak.trim().to_ascii_lowercase().as_str() {
                            "enqueue" => "queue_push".to_string(),
                            "send_agent_msg" => "agent_message".to_string(),
                            "adapter" => "adapter_invoke".to_string(),
                            "start_bundle" => "bundle_run".to_string(),
                            other => other.to_string(),
                        };
                        action_map.insert("kind".to_string(), json!(norm));
                    }
                    if let Some(seat) = action_seat {
                        action_map.insert("agent_target".to_string(), json!(seat));
                    }
                    if let Some(prompt) = action_prompt {
                        action_map.insert("message_template".to_string(), json!(prompt));
                    }
                    if let Some(ad) = action_adapter {
                        action_map.insert("adapter".to_string(), json!(ad));
                    }
                    if let Some(aq) = action_queue {
                        action_map.insert("target_queue".to_string(), json!(aq));
                    }
                    if let Some(am) = action_machine {
                        action_map.insert("agent_machine".to_string(), json!(am));
                    }
                    if let Some(ab) = action_bundle {
                        action_map.insert("bundle_id".to_string(), json!(ab));
                    }
                    if let Some(rv) = routes_val {
                        action_map.insert("routes".to_string(), rv);
                    }
                    if let Some(rmm) = route_match_mode {
                        action_map.insert("route_match_mode".to_string(), json!(rmm));
                    }

                    let mut action_extra = action_map
                        .get("extra")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();
                    if let Some(h) = action_harness {
                        action_extra.insert("harness".to_string(), json!(h));
                    }
                    if let Some(m) = action_model {
                        action_extra.insert("model".to_string(), json!(m));
                    }
                    if let Some(oq) = output_queue {
                        action_extra.insert("output_queue".to_string(), json!(oq));
                    }
                    if let Some(ig) = idle_grace_ms {
                        action_extra.insert("idle_grace_ms".to_string(), json!(ig));
                    }
                    if !action_extra.is_empty() {
                        action_map.insert("extra".to_string(), Value::Object(action_extra));
                    }

                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.create",
                        json!({
                            "name": name,
                            "description": description,
                            "kind": kind,
                            "enabled": !disabled,
                            "interval_ms": interval_ms,
                            "cron_expr": cron,
                            "max_concurrency": concurrency,
                            "rate_limit_per_min": rate_limit_per_min,
                            "max_iterations": max_ticks,
                            "source": source_obj,
                            "action": Value::Object(action_map),
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::List {
                    enabled_only,
                    kind,
                    all_machines,
                } => {
                    let resp = if all_machines {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "loop.overview",
                            json!({}),
                        )
                        .await?
                    } else {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "loop.list",
                            json!({
                                "enabled_only": enabled_only,
                                "kind": kind,
                            }),
                        )
                        .await?
                    };
                    print_rpc_response(&resp)?;
                }
                LoopAction::Get { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.get",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Pause { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.pause",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Resume { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.resume",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Delete { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.delete",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Run { name, dry_run } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.run_now",
                        json!({ "name": name, "dry_run": dry_run }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Logs { name, limit } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.logs",
                        json!({ "name": name, "limit": limit }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                LoopAction::Status => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "loop.status",
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
            }
        }
        Commands::Webhook { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                WebhookAction::Create {
                    slug,
                    target_queue,
                    target_machine,
                    auth_mode,
                    secret_ref,
                    hmac_format,
                    signature_header,
                    replay_header,
                    max_skew_secs,
                    extract_path,
                    split_array,
                    payload_schema_file,
                    payload_schema_json,
                    filter_json,
                    transform_json,
                    routes_json,
                    idempotency_template,
                    expose_via_hub,
                    allow_unauthenticated_remote,
                    disabled,
                    description,
                } => {
                    let effective_target_queue = match (target_machine, target_queue) {
                        (Some(tm), Some(tq)) if !tm.trim().is_empty() && !tq.contains(':') => {
                            Some(format!("{}:{}", tm.trim(), tq.trim()))
                        }
                        (_, tq) => tq,
                    };
                    let payload_schema: Option<Value> = if let Some(fp) = payload_schema_file {
                        Some(serde_json::from_str(&fs::read_to_string(fp)?)?)
                    } else if let Some(s) = payload_schema_json {
                        Some(serde_json::from_str(&s)?)
                    } else {
                        None
                    };
                    let filter_val: Option<Value> = match filter_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --filter-json: {e}"))?,
                        ),
                        None => None,
                    };
                    let transform_val: Option<Value> = match transform_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --transform-json: {e}"))?,
                        ),
                        None => None,
                    };
                    let routes_val: Option<Value> = match routes_json {
                        Some(s) => Some(
                            serde_json::from_str(&s)
                                .map_err(|e| format!("invalid --routes-json: {e}"))?,
                        ),
                        None => None,
                    };
                    let idem_field = idempotency_template.map(|t| {
                        let tr = t.trim();
                        if let Some(inner) = tr.strip_prefix("{{").and_then(|s| s.strip_suffix("}}"))
                        {
                            inner.trim().to_string()
                        } else {
                            tr.to_string()
                        }
                    });
                    let mut payload = json!({
                        "slug": slug,
                        "description": description,
                        "enabled": !disabled,
                        "auth_mode": auth_mode,
                        "auth_format": hmac_format,
                        "secret_name": secret_ref,
                        "signature_header": signature_header,
                        "delivery_id_header": replay_header,
                        "max_skew_secs": max_skew_secs,
                        "extract_path": extract_path,
                        "split_array": split_array,
                        "payload_schema": payload_schema,
                        "filter": filter_val,
                        "transform": transform_val,
                        "target_queue": effective_target_queue,
                        "idempotency_field": idem_field,
                        "expose_via_hub": expose_via_hub,
                        "allow_unauthenticated_remote": allow_unauthenticated_remote,
                    });
                    if let Some(rv) = routes_val
                        && let Some(obj) = payload.as_object_mut()
                    {
                        obj.insert("routes".to_string(), rv);
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "webhook.create",
                        payload,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                WebhookAction::List { all_machines } => {
                    let method = if all_machines {
                        "webhook.overview"
                    } else {
                        "webhook.list"
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        method,
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                WebhookAction::Get { slug } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "webhook.get",
                        json!({ "slug": slug }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                WebhookAction::Delete { slug } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "webhook.delete",
                        json!({ "slug": slug }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                WebhookAction::Test {
                    slug,
                    payload,
                    payload_file,
                    headers,
                    dry_run,
                } => {
                    let raw_payload = if let Some(fp) = payload_file {
                        fs::read_to_string(fp)?
                    } else if let Some(p) = payload {
                        p
                    } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        let mut buf = String::new();
                        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf);
                        buf
                    } else {
                        "{}".to_string()
                    };
                    let parsed_payload: Value = if raw_payload.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&raw_payload)
                            .unwrap_or_else(|_| Value::String(raw_payload))
                    };
                    let mut hdr_map = Map::new();
                    for h in headers {
                        let split = h.split_once(':').or_else(|| h.split_once('='));
                        let Some((k, v)) = split else {
                            return Err(format!(
                                "invalid --header '{h}': expected Key:Value or Key=Value"
                            )
                            .into());
                        };
                        hdr_map.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
                    }
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "webhook.test",
                        json!({
                            "slug": slug,
                            "payload": parsed_payload,
                            "headers": Value::Object(hdr_map),
                            "dry_run": dry_run,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                WebhookAction::Status => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "webhook.status",
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
            }
        }
        Commands::Flow { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                FlowAction::Apply { file, dry_run } => {
                    let raw = if file == "-" {
                        let mut buf = Vec::new();
                        std::io::Read::take(std::io::stdin(), 5 * 1024 * 1024 + 1)
                            .read_to_end(&mut buf)?;
                        if buf.len() > 5 * 1024 * 1024 {
                            return Err("flow manifest from stdin exceeded 5 MiB limit".into());
                        }
                        String::from_utf8(buf)?
                    } else {
                        fs::read_to_string(&file)?
                    };
                    let trimmed = raw.trim_start();
                    let is_json = (file.to_ascii_lowercase().ends_with(".json")
                        || trimmed.starts_with('{'))
                        && serde_json::from_str::<Value>(&raw).is_ok();
                    let params = if is_json {
                        json!({ "manifest_json": raw, "dry_run": dry_run })
                    } else {
                        json!({ "manifest_yaml": raw, "dry_run": dry_run })
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "flow.apply",
                        params,
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                FlowAction::List { all_machines } => {
                    let method = if all_machines {
                        "flow.overview"
                    } else {
                        "flow.list"
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        method,
                        json!({}),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                FlowAction::Get { name } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "flow.get",
                        json!({ "name": name }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                FlowAction::Delete { name, cascade } => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "flow.delete",
                        json!({ "name": name, "cascade": cascade }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
            }
        }
        Commands::Msg { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                MsgAction::Send {
                    to_seat,
                    body,
                    body_flag,
                    to_machine,
                    from,
                    lane,
                    subject,
                    correlation_id,
                    reply_to,
                    priority,
                    ttl_ms,
                    no_wait_idle,
                    mailbox_only,
                    wake,
                    no_wake,
                    no_reply_needed,
                } => {
                    let eff_from = from.or_else(|| {
                        std::env::var("LATTICE_SEAT_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    });
                    let raw_body = if let Some(b) = body.or(body_flag) {
                        b
                    } else if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        let mut buf = String::new();
                        std::io::Read::take(std::io::stdin(), 1024 * 1024 + 1)
                            .read_to_string(&mut buf)?;
                        if buf.len() > 1024 * 1024 {
                            return Err("message body from stdin exceeded 1 MiB limit".into());
                        }
                        buf.trim_end_matches(['\r', '\n']).to_string()
                    } else {
                        return Err(
                            "msg send requires a message body argument, --body <text>, or piped stdin"
                                .into(),
                        );
                    };
                    let body_val = match serde_json::from_str::<Value>(&raw_body) {
                        Ok(v @ Value::Object(_)) | Ok(v @ Value::Array(_)) => v,
                        _ => Value::String(raw_body),
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.send",
                        json!({
                            "to_seat": to_seat,
                            "to_machine": to_machine,
                            "from_seat": eff_from,
                            "lane": lane,
                            "subject": subject,
                            "body": body_val,
                            "correlation_id": correlation_id,
                            "reply_to": reply_to,
                            "priority": priority,
                            "ttl_ms": ttl_ms,
                            "require_idle": !no_wait_idle,
                            "no_pty_inject": mailbox_only,
                            "wake_agent": if no_wake { false } else if wake { true } else { !no_reply_needed },
                            "no_reply_needed": no_reply_needed,
                        }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        check_rpc_error(&resp)?;
                        let res = resp.get("result").unwrap_or(&resp);
                        if res["forwarded"].as_bool().unwrap_or(false) {
                            println!(
                                "Forwarded to remote machine '{}' (target={})",
                                res["to_machine"].as_str().unwrap_or(""),
                                to_seat
                            );
                        } else {
                            let mid = res["msg_id"].as_str().unwrap_or("");
                            let dest = res["delivered_to_name"]
                                .as_str()
                                .or_else(|| res["delivered_to"].as_str())
                                .unwrap_or(&to_seat);
                            let dest_seat = res["delivered_to"].as_str().unwrap_or("");
                            let lane_str = res["lane"].as_str().unwrap_or("default");
                            let status = res["recipient_status"].as_str().unwrap_or("queued");
                            let wake = res["wakeup_method"].as_str().unwrap_or("queued");
                            println!(
                                "Sent {mid} -> {dest} ({dest_seat}) [lane={lane_str}, status={status}, wakeup={wake}]"
                            );
                            if let Some(unread) = res["your_unread_count"].as_u64().filter(|&n| n > 0) {
                                println!(
                                    "Notice: you have {unread} unread message(s) — run `lattice msg inbox --ack` to read."
                                );
                            }
                        }
                    }
                }
                MsgAction::Inbox {
                    seat,
                    lane,
                    thread,
                    from,
                    status,
                    ack,
                    limit,
                } => {
                    let eff_seat = seat
                        .or_else(|| {
                            std::env::var("LATTICE_SEAT_ID")
                                .ok()
                                .filter(|s| !s.trim().is_empty())
                        });
                    let eff_status = status.filter(|s| !s.eq_ignore_ascii_case("all"));
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.inbox",
                        json!({
                            "seat_id": eff_seat,
                            "lane": lane,
                            "thread_id": thread,
                            "from_seat": from,
                            "status": eff_status,
                            "auto_ack": ack,
                            "limit": limit,
                        }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        print_msg_batch_human(&resp, "INBOX")?;
                    }
                }
                MsgAction::Wait {
                    seat,
                    lane,
                    thread,
                    from,
                    timeout_ms,
                    no_ack,
                } => {
                    let eff_seat = seat.or_else(|| {
                        std::env::var("LATTICE_SEAT_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    });
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.wait",
                        json!({
                            "seat_id": eff_seat,
                            "lane": lane,
                            "thread_id": thread,
                            "from_seat": from,
                            "timeout_ms": timeout_ms,
                            "auto_ack": !no_ack,
                        }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        print_msg_batch_human(&resp, "RECEIVED")?;
                    }
                }
                MsgAction::Peers { seat } => {
                    let eff_seat = seat.or_else(|| {
                        std::env::var("LATTICE_SEAT_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    });
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.peers",
                        json!({ "seat_id": eff_seat }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        check_rpc_error(&resp)?;
                        let res = resp.get("result").unwrap_or(&resp);
                        let peers = res["peers"].as_array().cloned().unwrap_or_default();
                        println!("ONLINE PEERS ({}):", peers.len());
                        for p in &peers {
                            let mark = if p["is_self"].as_bool().unwrap_or(false) { " (YOU)" } else { "" };
                            println!(
                                "  - {:<16} seat={}  ws={}  state={}  unread={}{}",
                                p["name"].as_str().unwrap_or(""),
                                p["seat_id"].as_str().unwrap_or(""),
                                p["workspace_name"].as_str().unwrap_or(""),
                                p["state"].as_str().unwrap_or(""),
                                p["unread_count"].as_u64().unwrap_or(0),
                                mark
                            );
                        }
                        if let Some(other) = res["other_workspaces_peers_count"].as_u64().filter(|&n| n > 0) {
                            println!("  (+{other} peer(s) in other workspaces; pass --json or scope=all to inspect)");
                        }
                        println!("Tip: `lattice msg send <name> \"<text>\" --lane <topic>` · `lattice msg wait` · `lattice msg inbox --ack`");
                    }
                }
                MsgAction::Whoami { seat, name } => {
                    let eff_seat = seat.or_else(|| {
                        std::env::var("LATTICE_SEAT_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    });
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.whoami",
                        json!({
                            "seat_id": eff_seat,
                            "name": name,
                        }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        check_rpc_error(&resp)?;
                        let res = resp.get("result").unwrap_or(&resp);
                        let me = &res["self"];
                        println!(
                            "YOU: {} (seat={}, ws={}, unread={})",
                            me["name"].as_str().unwrap_or(me["seat_id"].as_str().unwrap_or("unknown")),
                            me["seat_id"].as_str().unwrap_or(""),
                            me["workspace_name"].as_str().unwrap_or(""),
                            me["unread_count"].as_u64().unwrap_or(0),
                        );
                        let mates = res["teammates"].as_array().cloned().unwrap_or_default();
                        if mates.is_empty() {
                            println!("TEAMMATES: (none online in this workspace)");
                        } else {
                            println!("TEAMMATES ({}):", mates.len());
                            for t in &mates {
                                println!(
                                    "  - {:<16} seat={}  state={}  unread={}",
                                    t["name"].as_str().unwrap_or(""),
                                    t["seat_id"].as_str().unwrap_or(""),
                                    t["state"].as_str().unwrap_or(""),
                                    t["unread_count"].as_u64().unwrap_or(0),
                                );
                            }
                        }
                    }
                }
                MsgAction::Ack {
                    msg_id,
                    seat,
                    result,
                } => {
                    let parsed_res = result.map(|r| {
                        serde_json::from_str::<Value>(&r).unwrap_or_else(|_| Value::String(r))
                    });
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.ack",
                        json!({
                            "msg_id": msg_id,
                            "seat_id": seat,
                            "result": parsed_res,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                MsgAction::Reply {
                    in_reply_to,
                    body_flag,
                    body,
                    from,
                    lane,
                    no_reply_needed,
                } => {
                    let eff_from = from.or_else(|| {
                        std::env::var("LATTICE_SEAT_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                    });
                    let (eff_in_reply_to, eff_body) = match (in_reply_to, body_flag, body) {
                        (Some(mid), Some(b), _) => (Some(mid), b),
                        (Some(mid), None, Some(b)) => (Some(mid), b),
                        (None, Some(b), _) => (None, b),
                        (Some(b), None, None) if !b.starts_with("am_") => (None, b),
                        _ => {
                            return Err("msg reply requires a reply body (e.g. `lattice msg reply <msg_id> \"text\"` or `--body \"text\"`)".into());
                        }
                    };
                    let body_val = match serde_json::from_str::<Value>(&eff_body) {
                        Ok(v @ Value::Object(_)) | Ok(v @ Value::Array(_)) => v,
                        _ => Value::String(eff_body),
                    };
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "msg.reply",
                        json!({
                            "in_reply_to": eff_in_reply_to,
                            "body": body_val,
                            "from_seat": eff_from,
                            "lane": lane,
                            "no_reply_needed": no_reply_needed,
                        }),
                    )
                    .await?;
                    if cli.json {
                        print_session_rpc_result(&resp)?;
                    } else {
                        check_rpc_error(&resp)?;
                        let res = resp.get("result").unwrap_or(&resp);
                        let mid = res["msg_id"].as_str().unwrap_or("");
                        let dest = res["delivered_to_name"]
                            .as_str()
                            .or_else(|| res["delivered_to"].as_str())
                            .unwrap_or("");
                        let lane_str = res["lane"].as_str().unwrap_or("default");
                        let orig = res["in_reply_to"].as_str().unwrap_or("");
                        let status = res["recipient_status"].as_str().unwrap_or("queued");
                        println!("Replied {mid} -> {dest} [lane={lane_str}, in_reply_to={orig}, status={status}]");
                        if let Some(unread) = res["your_unread_count"].as_u64().filter(|&n| n > 0) {
                            println!("Notice: you have {unread} unread message(s) — run `lattice msg inbox --ack` to read.");
                        }
                    }
                }
                MsgAction::List {
                    correlation_id,
                    seat,
                    status,
                    limit,
                    all_machines,
                } => {
                    let resp = if all_machines {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "msg.overview",
                            json!({}),
                        )
                        .await?
                    } else {
                        let eff_status = status.filter(|s| !s.eq_ignore_ascii_case("all"));
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "msg.list",
                            json!({
                                "correlation_id": correlation_id,
                                "seat_id": seat,
                                "status": eff_status,
                                "limit": limit,
                            }),
                        )
                        .await?
                    };
                    print_rpc_response(&resp)?;
                }
            }
        }
        Commands::Tls { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                TlsAction::Init {
                    dir,
                    alg,
                    days,
                    sans,
                    force,
                } => {
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let out = run_tls_init(&tls_dir, &alg, days, &sans, force)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Initialized Lattice TLS 1.3 mTLS PKI in {}", tls_dir.display());
                        println!(
                            "  CA     : {}",
                            out["ca_fingerprint_sha256"].as_str().unwrap_or("")
                        );
                        println!(
                            "  daemon : {}",
                            out["daemon_fingerprint_sha256"].as_str().unwrap_or("")
                        );
                        println!(
                            "  ui/hub : {}",
                            out["ui_fingerprint_sha256"].as_str().unwrap_or("")
                        );
                        println!(
                            "  cli    : {}",
                            out["cli_fingerprint_sha256"].as_str().unwrap_or("")
                        );
                        println!("  note   : private keys written with mode 0600 (never printed)");
                    }
                }
                TlsAction::Issue {
                    role_pos,
                    role_flag,
                    name,
                    dir,
                    out_dir,
                    sans,
                    alg,
                    days,
                    force,
                } => {
                    let raw_role = role_pos
                        .or(role_flag)
                        .ok_or("tls issue requires a role: daemon | hub | cli | peer")?;
                    let ca_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let dest_dir = out_dir.unwrap_or_else(|| ca_dir.clone());
                    let out = run_tls_issue(
                        &ca_dir,
                        &dest_dir,
                        &raw_role,
                        name.as_deref(),
                        &sans,
                        &alg,
                        days,
                        force,
                    )?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                            "Issued {} certificate '{}' -> {}",
                            out["role"].as_str().unwrap_or(""),
                            out["subject_cn"].as_str().unwrap_or(""),
                            out["cert_path"].as_str().unwrap_or("")
                        );
                        println!(
                            "  sha256    : {}",
                            out["fingerprint_sha256"].as_str().unwrap_or("")
                        );
                        println!(
                            "  not_after : {}",
                            out["not_after_rfc3339"].as_str().unwrap_or("")
                        );
                    }
                }
                TlsAction::Import {
                    ca,
                    cert,
                    key,
                    dir,
                    role,
                    to_vault,
                } => {
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let (cert_role, stem) = parse_tls_role(&role)?;
                    let ca_pem = read_regular_file_no_symlink(&ca)?;
                    let cert_pem = read_regular_file_no_symlink(&cert)?;
                    let key_bytes = ZeroizingBytes(read_regular_file_bytes_no_symlink(&key)?);
                    let key_pem = ZeroizingString::new(
                        std::str::from_utf8(key_bytes.as_slice())
                            .map_err(|_| "private key file is not valid UTF-8 PEM")?
                            .to_string(),
                    );
                    let meta = lattice_ipc::x509::validate_mtls_bundle(
                        &ca_pem,
                        &cert_pem,
                        key_pem.as_str(),
                        cert_role,
                    )
                    .map_err(|e| format!("mTLS bundle validation failed: {e}"))?;

                    if to_vault {
                        let ca_b64 = tui_clipboard::base64_encode(ca_pem.as_bytes());
                        let cert_b64 = tui_clipboard::base64_encode(cert_pem.as_bytes());
                        let key_b64 = ZeroizingString::new(tui_clipboard::base64_encode(
                            key_bytes.as_slice(),
                        ));
                        drop(key_bytes);
                        drop(key_pem);

                        let (cert_kind, key_kind) = if stem == "cli" {
                            ("client_cert", "client_key")
                        } else {
                            ("server_cert", "server_key")
                        };
                        let ca_secret = "mtls_ca".to_string();
                        let cert_secret = format!("mtls_{stem}_cert");
                        let key_secret = format!("mtls_{stem}_key");

                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "vault.set",
                            json!({
                                "name": ca_secret,
                                "kind": "ca_cert",
                                "description": "Imported mTLS CA certificate",
                                "value_b64": ca_b64,
                            }),
                        )
                        .await?;
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "vault.set",
                            json!({
                                "name": cert_secret,
                                "kind": cert_kind,
                                "description": format!("Imported mTLS {stem} certificate"),
                                "value_b64": cert_b64,
                            }),
                        )
                        .await?;
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "vault.set",
                            json!({
                                "name": key_secret,
                                "kind": key_kind,
                                "description": format!("Imported mTLS {stem} private key"),
                                "value_b64": key_b64.as_str(),
                            }),
                        )
                        .await?;
                        drop(key_b64);
                        if stem == "daemon" {
                            let _ = call_daemon_or_remote_rpc(
                                &runtime_dir,
                                remote_machine.as_deref(),
                                web_port,
                                "settings.update",
                                json!({
                                    "mtls_vault_ca": ca_secret,
                                    "mtls_vault_cert": cert_secret,
                                    "mtls_vault_key": key_secret,
                                }),
                            )
                            .await;
                        }
                        let out = json!({
                            "ok": true,
                            "storage": "vault",
                            "role": stem,
                            "vault_secrets": [ca_secret, cert_secret, key_secret],
                            "cert": meta,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        ensure_private_dir(&tls_dir)?;
                        let ca_dest = tls_dir.join("ca.crt");
                        let cert_dest = tls_dir.join(format!("{stem}.crt"));
                        let key_dest = tls_dir.join(format!("{stem}.key"));
                        lattice_ipc::x509::write_pem_atomic(&ca_dest, ca_pem.as_bytes(), 0o600)?;
                        lattice_ipc::x509::write_pem_atomic(
                            &cert_dest,
                            cert_pem.as_bytes(),
                            0o600,
                        )?;
                        let write_res = lattice_ipc::x509::write_pem_atomic(
                            &key_dest,
                            key_bytes.as_slice(),
                            0o600,
                        );
                        drop(key_bytes);
                        drop(key_pem);
                        write_res?;
                        let out = json!({
                            "ok": true,
                            "storage": "filesystem",
                            "tls_dir": tls_dir.display().to_string(),
                            "role": stem,
                            "files": [
                                ca_dest.display().to_string(),
                                cert_dest.display().to_string(),
                                key_dest.display().to_string(),
                            ],
                            "cert": meta,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    }
                }
                TlsAction::Enable {
                    required,
                    allow_fallback,
                    strict_web,
                    dir,
                } => {
                    let effective_required = lattice_ipc::tls::resolve_mtls_required_default(
                        true,
                        required,
                        allow_fallback,
                    );
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    if remote_machine.is_none() {
                        validate_local_pki_dir(&tls_dir)?;
                    }
                    let settings_resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "settings.update",
                        json!({
                            "mtls_enabled": true,
                            "mtls_required": effective_required,
                            "mtls_strict_web": strict_web,
                            "mtls_tls_dir": tls_dir.display().to_string(),
                        }),
                    )
                    .await?;
                    let reload_resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "tls.reload",
                        json!({}),
                    )
                    .await
                    .ok();
                    let out = json!({
                        "ok": settings_resp.get("error").is_none_or(|e| e.is_null()),
                        "mtls_enabled": true,
                        "mtls_required": effective_required,
                        "mtls_strict_web": strict_web,
                        "tls_dir": tls_dir.display().to_string(),
                        "settings": settings_resp,
                        "reload": reload_resp,
                    });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                    check_rpc_error(&settings_resp)?;
                }
                TlsAction::Disable => {
                    let resp = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "settings.update",
                        json!({
                            "mtls_enabled": false,
                            "mtls_required": false,
                            "mtls_strict_web": false,
                        }),
                    )
                    .await?;
                    print_rpc_response(&resp)?;
                }
                TlsAction::Rotate {
                    role,
                    dir,
                    sans,
                    days,
                    alg,
                    reload: _,
                    no_reload,
                } => {
                    let should_reload = !no_reload;
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let roles_to_rotate: Vec<&str> = match role.trim().to_ascii_lowercase().as_str()
                    {
                        "all" => vec!["daemon", "hub", "cli"],
                        "daemon" => vec!["daemon"],
                        "hub" | "ui" => vec!["hub"],
                        "cli" | "client" => vec!["cli"],
                        other => {
                            return Err(format!(
                                "invalid --role '{other}': expected daemon | hub | cli | all"
                            )
                            .into());
                        }
                    };
                    let mut rotated = Vec::new();
                    for r in roles_to_rotate {
                        let res = run_tls_issue(
                            &tls_dir,
                            &tls_dir,
                            r,
                            None,
                            &sans,
                            &alg,
                            days,
                            true,
                        )?;
                        rotated.push(res);
                    }
                    let daemon_reload = if should_reload {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "tls.reload",
                            json!({}),
                        )
                        .await
                        .ok()
                    } else {
                        None
                    };
                    let hub_reload = if should_reload && remote_machine.is_none() {
                        hub_http_post_json(&runtime_dir, web_port, "/api/tls/reload", b"{}")
                            .await
                            .ok()
                    } else {
                        None
                    };
                    let out = json!({
                        "ok": true,
                        "tls_dir": tls_dir.display().to_string(),
                        "rotated": rotated,
                        "reloaded": should_reload,
                        "daemon_reload": daemon_reload,
                        "hub_reload": hub_reload,
                    });
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                TlsAction::Status { dir } => {
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let local_status = collect_local_tls_status(&tls_dir, &runtime_dir);
                    let daemon_status = call_daemon_or_remote_rpc(
                        &runtime_dir,
                        remote_machine.as_deref(),
                        web_port,
                        "tls.status",
                        json!({}),
                    )
                    .await
                    .ok()
                    .and_then(|v| v.get("result").cloned());
                    let out = json!({
                        "tls_dir": tls_dir.display().to_string(),
                        "local_pki": local_status["certs"],
                        "discovery": local_status["discovery"],
                        "env": local_status["env"],
                        "daemon": daemon_status,
                    });
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Lattice TLS 1.3 mTLS Status");
                        println!("  tls_dir   : {}", tls_dir.display());
                        if let Some(d) = daemon_status.as_ref() {
                            let en = d["enabled"].as_bool().unwrap_or(false);
                            let req = d["required"].as_bool().unwrap_or(false);
                            println!(
                                "  daemon    : enabled={en} required={req} control_tls_port={}",
                                d["control_tls_port"]
                            );
                        } else {
                            println!("  daemon    : not running or unreachable");
                        }
                        if let Some(certs) = local_status["certs"].as_object() {
                            for (label, info) in certs {
                                if info.is_null() {
                                    println!("  {label:<9} : not present");
                                } else if let Some(err) = info.get("error").and_then(|e| e.as_str())
                                {
                                    println!("  {label:<9} : error ({err})");
                                } else {
                                    println!(
                                        "  {label:<9} : cn={} days_left={} sha256={}",
                                        info["subject_cn"].as_str().unwrap_or(""),
                                        info["days_until_expiry"].as_i64().unwrap_or(0),
                                        info["fingerprint_sha256"]
                                            .as_str()
                                            .unwrap_or("")
                                            .chars()
                                            .take(16)
                                            .collect::<String>(),
                                    );
                                }
                            }
                        }
                    }
                }
                TlsAction::Test {
                    host,
                    port,
                    fallback_port,
                    ca,
                    cert,
                    key,
                    server_name,
                    fingerprint,
                    dir,
                    pqc_required,
                } => {
                    let machine_target = cli
                        .machine
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let resp = if let Some(machine_id) = machine_target {
                        run_hub_machine_test_mtls(
                            &runtime_dir,
                            web_port,
                            machine_id,
                            port,
                            ca.as_deref(),
                            cert.as_deref(),
                            key.as_deref(),
                            server_name.as_deref(),
                            fingerprint.as_deref(),
                        )
                        .await?
                    } else {
                        let target_host = host
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("127.0.0.1")
                            .to_string();
                        let disc = lattice_ipc::tls::load_mtls_discovery(&runtime_dir);
                        let target_port = port.unwrap_or_else(|| {
                            disc.as_ref()
                                .filter(|d| d.control_tls_port > 0)
                                .map(|d| d.control_tls_port)
                                .unwrap_or(DEFAULT_MTLS_PORT)
                        });
                        let effective_fallback_port = fallback_port.or_else(|| {
                            let matches_web_mtls = disc
                                .as_ref()
                                .and_then(|d| d.web_mtls_port)
                                .is_some_and(|p| p == target_port);
                            if target_port == DEFAULT_MTLS_PORT || matches_web_mtls {
                                Some(web_port)
                            } else {
                                None
                            }
                        });
                        run_direct_mtls_test(DirectMtlsTestOpts {
                            host: target_host,
                            port: target_port,
                            fallback_port: effective_fallback_port,
                            ca,
                            cert,
                            key,
                            dir,
                            server_name,
                            fingerprint,
                            pqc_required,
                        })
                        .await?
                    };
                    let ok = print_mtls_test_result(&resp, cli.json)?;
                    if !ok {
                        std::process::exit(1);
                    }
                }
                TlsAction::Guide => {
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&json!({
                            "guide": lattice_ipc::pairing::tls_guide_text()
                        }))?);
                    } else {
                        println!("{}", lattice_ipc::pairing::tls_guide_text());
                    }
                }
                TlsAction::Pair {
                    label,
                    san,
                    mtls_port,
                    days,
                    alg,
                    passphrase,
                    format,
                    dir,
                } => {
                    let tls_dir = dir.unwrap_or_else(lattice_ipc::tls::default_tls_dir);
                    let key_alg = match alg.trim().to_ascii_lowercase().as_str() {
                        "ed25519" => lattice_ipc::x509::KeyAlg::Ed25519,
                        _ => lattice_ipc::x509::KeyAlg::P256,
                    };
                    let host_label = std::env::var("HOSTNAME")
                        .or_else(|_| std::env::var("USER"))
                        .unwrap_or_else(|_| "lattice-host".to_string());

                    // Ensure PKI exists before activating fail-shut mTLS on the local host.
                    if !tls_dir.join("ca.crt").exists()
                        || !tls_dir.join("ca.key").exists()
                        || !tls_dir.join("ui.crt").exists()
                    {
                        let _ = lattice_ipc::x509::init_pki_dir(
                            &tls_dir,
                            &host_label,
                            3650,
                            days.max(365),
                            key_alg,
                            false,
                        )
                        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    }

                    // Auto-enable fail-shut mTLS on the local host (works whether `lattice up` ran before OR after `lattice tls pair`!).
                    let mut live_mtls_port: Option<u16> = None;
                    let mut live_tailcat_key: Option<String> = None;
                    if remote_machine.is_none() {
                        // 1) If full Web UI (`web/server.mjs`) is running on `web_port`, activate live fail-shut mTLS via PATCH /api/machines/local.
                        let mut patch_body = json!({
                            "mtls": true,
                            "mtls_required": true,
                        });
                        if let Some(mp) = mtls_port {
                            patch_body["mtls_port"] = json!(mp);
                        }
                        if let Ok(body_bytes) = serde_json::to_vec(&patch_body)
                            && let Ok((st, parsed)) = hub_http_request_json(
                                &runtime_dir,
                                web_port,
                                "PATCH",
                                "/api/machines/local",
                                Some(&body_bytes),
                            )
                            .await
                            && st < 400
                        {
                            live_mtls_port = parsed
                                .get("mtls_port")
                                .and_then(Value::as_u64)
                                .and_then(|n| u16::try_from(n).ok())
                                .filter(|&p| p > 0);
                            if let Ok((tc_st, tc_parsed)) = hub_http_request_json(
                                &runtime_dir,
                                web_port,
                                "GET",
                                "/api/tailcat/host",
                                None,
                            )
                            .await
                                && tc_st < 400
                            {
                                live_tailcat_key = tc_parsed
                                    .get("address")
                                    .and_then(Value::as_str)
                                    .filter(|s| s.starts_with("tc"))
                                    .map(str::to_string);
                            }
                        } else {
                            // 2) Pure-Rust headless host or pre-start: persist fail-shut mTLS preference on daemon + mtls.json,
                            //    and if standalone host is running in plaintext HTTP mode, restart it in mTLS mode!
                            let chosen_port = mtls_port
                                .or_else(|| {
                                    lattice_ipc::tls::load_mtls_discovery(&runtime_dir)
                                        .and_then(|d| d.web_mtls_port)
                                        .filter(|&p| p > 0)
                                })
                                .unwrap_or(web_port);
                            live_mtls_port = Some(chosen_port);
                            let mut disc = lattice_ipc::tls::load_mtls_discovery(&runtime_dir)
                                .unwrap_or(lattice_ipc::tls::MtlsDiscovery {
                                    version: 1,
                                    enabled: true,
                                    required: true,
                                    pqc_required: lattice_ipc::tls::pqc_env_required(),
                                    min_tls_version: "1.3".to_string(),
                                    bind: "127.0.0.1".to_string(),
                                    control_tls_port: 0,
                                    pty_tls_port: 0,
                                    web_mtls_port: Some(chosen_port),
                                    unix_sockets_enabled: true,
                                    ca_fingerprint_sha256: String::new(),
                                    daemon_cert_fingerprint_sha256: String::new(),
                                    daemon_cert_not_after: String::new(),
                                    pid: 0,
                                    updated_at: String::new(),
                                });
                            disc.enabled = true;
                            disc.required = true;
                            disc.web_mtls_port = Some(chosen_port);
                            let _ = lattice_core::platform::ensure_private_dir(&runtime_dir);
                            let _ = lattice_ipc::tls::write_mtls_discovery(&runtime_dir, &disc);

                            if let Ok(mut c) =
                                ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await
                            {
                                let _ = c
                                    .call(
                                        "settings.update",
                                        json!({
                                            "mtls_enabled": true,
                                            "mtls_required": true,
                                            "mtls_tls_dir": tls_dir.display().to_string(),
                                        }),
                                    )
                                    .await;
                            }

                            // If standalone host is currently running in plaintext HTTP, bounce it into mTLS mode
                            let host_opts = host::HostOptions {
                                runtime_dir: runtime_dir.clone(),
                                data_dir: cli.data_dir.clone(),
                                orchestrator_harness: cli.orchestrator_harness.clone(),
                                bind: "127.0.0.1".to_string(),
                                port: chosen_port,
                            };
                            if let Ok(st) = host::host_status(&host_opts)
                                && st["running"].as_bool() == Some(true)
                                && st["mtls"].as_bool() != Some(true)
                            {
                                unsafe {
                                    std::env::set_var("LATTICE_MTLS", "1");
                                    std::env::set_var("LATTICE_MTLS_REQUIRED", "1");
                                }
                                let _ = host::stop_host(&host_opts);
                                let _ = host::ensure_host(&host_opts);
                            }

                            // Check if detached Tailcat is already running so we can print both keys together
                            if let Some(addr) = host::current_standalone_tailcat_addr(&runtime_dir)
                            {
                                live_tailcat_key = Some(addr);
                            }
                        }
                    }

                    let resolved_mtls_port = live_mtls_port
                        .or(mtls_port)
                        .or_else(|| {
                            lattice_ipc::tls::load_mtls_discovery(&runtime_dir)
                                .and_then(|d| d.web_mtls_port)
                                .filter(|&p| p > 0)
                        })
                        .unwrap_or(web_port);

                    let paired = lattice_ipc::pairing::generate_host_ui_pairing_bundle(
                        &tls_dir,
                        &host_label,
                        &label,
                        &san,
                        resolved_mtls_port,
                        days,
                        key_alg,
                        passphrase.as_deref(),
                    )
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    let _ = lattice_storage::append_audit_event(
                        lattice_storage::AuditSeverity::Info,
                        "tls.pair_issued",
                        "cli",
                        Some(&paired.client_cn),
                        Some(&paired.client_fingerprint_sha256),
                        "local",
                        "ok",
                        Some(&format!("encrypted={} mtls_port={}", paired.encrypted, paired.mtls_port)),
                    );
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "bundle": paired.bundle.as_str(),
                                "tailcat_key": live_tailcat_key,
                                "mtls_enabled": true,
                                "mtls_required": true,
                                "encrypted": paired.encrypted,
                                "server_name": paired.server_name,
                                "mtls_port": paired.mtls_port,
                                "server_fingerprint_sha256": paired.server_fingerprint_sha256,
                                "ca_fingerprint_sha256": paired.ca_fingerprint_sha256,
                                "client_cn": paired.client_cn,
                                "client_fingerprint_sha256": paired.client_fingerprint_sha256,
                                "not_after": paired.not_after,
                            }))?
                        );
                    } else if format.eq_ignore_ascii_case("pem") {
                        println!("# Host Server SHA-256 Fingerprint: {}", paired.server_fingerprint_sha256);
                        println!("# mTLS Port: {}  SAN: {}  Client CN: {}\n", paired.mtls_port, paired.server_name, paired.client_cn);
                        println!("--- CA CERTIFICATE (ca.crt) ---\n{}", paired.ca_pem);
                        println!("--- WEB UI CLIENT CERTIFICATE ({}.crt) ---\n{}", paired.client_cn, paired.client_cert_pem);
                        println!("--- WEB UI CLIENT PRIVATE KEY ({}.key) [SECRET] ---\n{}", paired.client_cn, paired.client_key_pem.as_str());
                    } else {
                        println!("mTLS Pairing Bundle generated (Client CN: {}, expires: {}, policy: fail-shut)", paired.client_cn, paired.not_after);
                        println!("  Server SHA-256 pin : {}", paired.server_fingerprint_sha256);
                        println!("  mTLS Port / SAN    : {} / {}", paired.mtls_port, paired.server_name);
                        println!("  Encrypted          : {}", if paired.encrypted { "YES (ChaCha20-Poly1305 + PBKDF2-SHA256)" } else { "NO (treat bundle as secret!)" });
                        println!();
                        if let Some(ref tk) = live_tailcat_key {
                            println!("Tailcat key : {tk}");
                        }
                        println!("Client cert : {}\n", paired.bundle.as_str());
                    }
                }
            }
        }
        Commands::Profile { action } => {
            handle_profile_action(action, &runtime_dir, cli.machine.as_deref(), cli.web_port, cli.json).await?;
        }
        Commands::Lockdown {
            revoke_peers,
            rotate_keys,
            reason,
        } => {
            let reason_str = reason
                .as_deref()
                .unwrap_or("operator invoked lattice lockdown");
            // 1. Apply lockdown profile on daemon (sets all 17 Mesh RBAC toggles OFF + logs CRITICAL audit)
            let mut daemon_locked = false;
            if let Ok(mut client) = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await {
                if let Ok(resp) = client
                    .call("security.lockdown", json!({ "reason": reason_str }))
                    .await
                    && resp.get("error").is_none()
                {
                    daemon_locked = true;
                }
            } else {
                let _ = lattice_storage::append_audit_event(
                    lattice_storage::AuditSeverity::Critical,
                    "security.lockdown",
                    "cli",
                    None,
                    None,
                    "local",
                    "ok",
                    Some(reason_str),
                );
            }
            // 2. Close Tailcat pairing window, optionally revoke all paired peers & rotate key
            let mut revoked_count = 0usize;
            if let Ok(mut reg) = lattice_tailcat::PeerRegistry::load() {
                reg.close_pair_window();
                reg.max_active_controllers = 0;
                if revoke_peers {
                    revoked_count = reg.revoke("all");
                }
                let _ = reg.save();
            }
            if rotate_keys {
                let kp = lattice_tailcat::key_file_path("lattice");
                let _ = lattice_tailcat::genkey(&kp, true);
            }
            // 3. Stop active host Tailcat server + evict remote controller lease
            let bind = BindContext {
                runtime_dir: runtime_dir.clone(),
                bus_sock: runtime_dir.join("bus.sock"),
                machine: None,
                web_port: cli.web_port,
            };
            let _ = call_session_rpc_sync(&bind, "machines.tailcat.stop", json!({ "remove_identity": false }));
            let summary = json!({
                "locked_down": true,
                "active_profile": "lockdown",
                "daemon_policy_locked": daemon_locked,
                "revoked_peers": revoked_count,
                "keys_rotated": rotate_keys,
                "pair_window_closed": true,
                "reason": reason_str,
            });
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("LOCKDOWN ACTIVE:");
                println!("  • Active profile        : lockdown (all 17 Mesh RBAC toggles OFF)");
                println!("  • Remote Tailcat tunnel : stopped & pairing window closed");
                println!("  • Active controllers    : evicted (max_active_controllers=0)");
                if revoke_peers {
                    println!("  • Revoked peers         : {revoked_count}");
                }
                if rotate_keys {
                    println!("  • Tailcat identity key  : rotated");
                }
                println!("  • Security audit log    : CRITICAL entry recorded");
                println!("\nTo re-enable later, run locally: lattice profile apply <work|pair-coding|homelab|full>");
            }
        }
        Commands::Audit { action } => {
            let log_path = lattice_storage::default_audit_log_path();
            match action {
                AuditAction::Tail { limit, severity, event } => {
                    let min_sev = severity.as_deref().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                        "info" => Some(lattice_storage::AuditSeverity::Info),
                        "warn" | "warning" => Some(lattice_storage::AuditSeverity::Warn),
                        "critical" | "crit" => Some(lattice_storage::AuditSeverity::Critical),
                        _ => None,
                    });
                    let entries = lattice_storage::read_audit_tail(
                        &log_path,
                        limit,
                        min_sev,
                        event.as_deref(),
                    )
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&json!({ "path": log_path.display().to_string(), "entries": entries }))?);
                    } else if entries.is_empty() {
                        println!("No audit entries found at {}", log_path.display());
                    } else {
                        for e in &entries {
                            println!(
                                "#{}  {}  {:<8}  {:<28}  actor={}  outcome={}  {}",
                                e.seq,
                                e.ts_utc,
                                e.severity.as_str(),
                                e.event,
                                e.actor_role,
                                e.outcome,
                                e.reason.as_deref().unwrap_or("")
                            );
                        }
                    }
                }
                AuditAction::Verify => {
                    let report = lattice_storage::verify_audit_chain(&log_path);
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else if report.ok {
                        println!(
                            "Audit chain VERIFIED OK ({} entries at {}).",
                            report.total_entries, report.path
                        );
                    } else {
                        eprintln!(
                            "Audit chain VERIFICATION FAILED at seq {:?}: {}",
                            report.broken_at_seq,
                            report.error.as_deref().unwrap_or("chain integrity violation")
                        );
                    }
                    if !report.ok {
                        std::process::exit(1);
                    }
                }
            }
        }
        Commands::Sandbox { action } => match action {
            SandboxAction::Status => {
                let caps = lattice_sandbox::probe_capabilities();
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&caps)?);
                } else {
                    println!("Lattice Zero-CVE Native OS Sandbox Capabilities ({})", caps.platform);
                    println!("  Zero 3rd-party crates : {}", caps.zero_third_party_crates);
                    println!("  Strict mode available : {}", caps.strict_available);
                    println!("  Linux bwrap           : {:?} (working={})", caps.bwrap_path, caps.bwrap_works);
                    println!("  Linux Landlock ABI    : {:?}", caps.landlock_abi);
                    println!("  Linux seccomp-bpf     : {}", caps.seccomp_supported);
                    println!("  macOS Seatbelt        : {:?}", caps.seatbelt_path);
                }
            }
            SandboxAction::Test => {
                let report = lattice_sandbox::run_sandbox_self_test()
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "OS Sandbox Self-Test [{}] — backend: {}",
                        if report.ok { "PASS" } else { "FAIL" },
                        report.backend
                    );
                    for c in &report.checks {
                        println!(
                            "  [{}] {}: {}",
                            if c.passed { "OK" } else { "FAIL" },
                            c.name,
                            c.detail
                        );
                    }
                }
                if !report.ok {
                    std::process::exit(1);
                }
            }
        },
        Commands::Policy { action } => {
            let remote_machine = normalize_remote_machine(cli.machine.as_deref());
            let web_port = cli.web_port;
            match action {
                PolicyAction::List { all_machines } => {
                    let resp = if all_machines {
                        let mut client =
                            ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                        client.call("policy.overview", json!({})).await?
                    } else {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            remote_machine.as_deref(),
                            web_port,
                            "policy.get",
                            json!({}),
                        )
                        .await?
                    };
                    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&resp)?);
                        }
                        return Err(err["message"]
                            .as_str()
                            .unwrap_or("policy query failed")
                            .into());
                    }
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&resp["result"])?);
                    } else if all_machines {
                        if let Some(local) = resp["result"].get("local") {
                            print_policy_table(local);
                        }
                        if let Some(peers) = resp["result"]["peers"].as_array() {
                            for peer in peers {
                                println!();
                                print_policy_table(peer);
                            }
                        }
                        if let Some(statuses) = resp["result"]["peer_status"].as_array() {
                            let issues: Vec<&Value> = statuses
                                .iter()
                                .filter(|s| s["status"].as_str() != Some("ok"))
                                .collect();
                            if !issues.is_empty() {
                                println!("\nUnreachable peers:");
                                for s in issues {
                                    println!(
                                        "  {} ({}): {}",
                                        s["machine_id"].as_str().unwrap_or("?"),
                                        s["status"].as_str().unwrap_or("error"),
                                        s["error"].as_str().unwrap_or("unavailable"),
                                    );
                                }
                            }
                        }
                    } else {
                        print_policy_table(&resp["result"]);
                    }
                }
                PolicyAction::Set { feature, value } => {
                    let enabled = parse_policy_bool(&value)?;
                    let resp = if let Some(ref peer) = remote_machine {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            Some(peer.as_str()),
                            web_port,
                            "policy.set",
                            json!({
                                "feature": feature,
                                "enabled": enabled,
                            }),
                        )
                        .await?
                    } else {
                        let mut client =
                            ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                        client
                            .call(
                                "policy.set",
                                json!({
                                    "feature": feature,
                                    "enabled": enabled,
                                }),
                            )
                            .await?
                    };
                    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&resp)?);
                        }
                        return Err(err["message"]
                            .as_str()
                            .unwrap_or("policy.set failed")
                            .into());
                    }
                    let result_val = resp.get("result").unwrap_or(&resp);
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(result_val)?);
                    } else {
                        print_policy_table(result_val);
                    }
                }
                PolicyAction::Reset => {
                    let resp = if let Some(ref peer) = remote_machine {
                        call_daemon_or_remote_rpc(
                            &runtime_dir,
                            Some(peer.as_str()),
                            web_port,
                            "policy.reset",
                            json!({}),
                        )
                        .await?
                    } else {
                        let mut client =
                            ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
                        client.call("policy.reset", json!({})).await?
                    };
                    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&resp)?);
                        }
                        return Err(err["message"]
                            .as_str()
                            .unwrap_or("policy.reset failed")
                            .into());
                    }
                    let result_val = resp.get("result").unwrap_or(&resp);
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(result_val)?);
                    } else {
                        print_policy_table(result_val);
                    }
                }
                PolicyAction::Profile { action } => {
                    handle_profile_action(
                        action,
                        &runtime_dir,
                        cli.machine.as_deref(),
                        cli.web_port,
                        cli.json,
                    )
                    .await?;
                }
            }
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
                    seat_default_harness,
                    seat_default_model,
                    seat_allowed_harnesses,
                    animation,
                    default_bundle,
                    clear_default_bundle,
                    semantic_memory,
                    cron_scheduler,
                    hotwash_enabled,
                    hotwash_harness,
                    hotwash_model,
                    memory_hot_days,
                    memory_cold_days,
                    trace_retention_days,
                    trace_max_spans,
                    otlp_ingest_enabled,
                    otlp_ingest_port,
                    otlp_export_enabled,
                    otlp_export_preset,
                    otlp_export_endpoint,
                    otlp_export_headers,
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
                    if let Some(sh) = seat_default_harness {
                        let clean = sh.trim().to_ascii_lowercase();
                        if clean.is_empty() || clean == "auto" || clean == "default" {
                            patch.insert("seat_default_harness".to_string(), Value::Null);
                        } else {
                            patch.insert("seat_default_harness".to_string(), json!(clean));
                        }
                    }
                    if let Some(sm) = seat_default_model {
                        let clean = sm.trim();
                        if clean.is_empty()
                            || clean.eq_ignore_ascii_case("default")
                            || clean.eq_ignore_ascii_case("auto")
                        {
                            patch.insert("seat_default_model".to_string(), Value::Null);
                        } else {
                            patch.insert("seat_default_model".to_string(), json!(clean));
                        }
                    }
                    if let Some(sa) = seat_allowed_harnesses {
                        let clean = sa.trim().to_ascii_lowercase();
                        if clean.is_empty() || clean == "all" || clean == "any" {
                            patch.insert("seat_allowed_harnesses".to_string(), Value::Null);
                        } else {
                            let list: Vec<String> = clean
                                .split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .collect();
                            patch.insert("seat_allowed_harnesses".to_string(), json!(list));
                        }
                    }
                    if let Some(a) = animation {
                        patch.insert("animation_mode".to_string(), json!(a));
                    }
                    if let Some(sm) = semantic_memory {
                        patch.insert("semantic_memory_enabled".to_string(), json!(sm));
                    }
                    if let Some(cs) = cron_scheduler {
                        patch.insert("cron_scheduler_enabled".to_string(), json!(cs));
                    }
                    if let Some(he) = hotwash_enabled {
                        patch.insert("hotwash_enabled".to_string(), json!(he));
                    }
                    if let Some(hh) = hotwash_harness {
                        patch.insert("hotwash_harness".to_string(), json!(hh));
                    }
                    if let Some(hm) = hotwash_model {
                        patch.insert("hotwash_model".to_string(), json!(hm));
                    }
                    if let Some(hd) = memory_hot_days {
                        patch.insert("memory_hot_to_cold_days".to_string(), json!(hd));
                    }
                    if let Some(cd) = memory_cold_days {
                        patch.insert("memory_cold_rolloff_days".to_string(), json!(cd));
                    }
                    if let Some(td) = trace_retention_days {
                        patch.insert("trace_retention_days".to_string(), json!(td));
                    }
                    if let Some(tm) = trace_max_spans {
                        patch.insert("trace_max_spans".to_string(), json!(tm));
                    }
                    if let Some(ie) = otlp_ingest_enabled {
                        patch.insert("otlp_ingest_enabled".to_string(), json!(ie));
                    }
                    if let Some(ip) = otlp_ingest_port {
                        patch.insert("otlp_ingest_port".to_string(), json!(ip));
                    }
                    if let Some(ee) = otlp_export_enabled {
                        patch.insert("otlp_export_enabled".to_string(), json!(ee));
                    }
                    if let Some(ep) = otlp_export_preset {
                        patch.insert("otlp_export_preset".to_string(), json!(ep));
                    }
                    if let Some(eu) = otlp_export_endpoint {
                        patch.insert("otlp_export_endpoint".to_string(), json!(eu));
                    }
                    if let Some(eh) = otlp_export_headers {
                        patch.insert("otlp_export_headers".to_string(), json!(eh));
                    }
                    if patch.is_empty() {
                        client.call("settings.get", json!({})).await?
                    } else {
                        client.call("settings.update", Value::Object(patch)).await?
                    }
                }
            };
            print_rpc_response(&resp)?;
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
            print_rpc_response(&resp)?;
        }
        Commands::Harness { action } => {
            if matches!(action, HarnessAction::Detect) {
                let detected = lattice_adapters::discover_installed_harnesses();
                let active_orch = ControlClient::connect_and_auth_cli(&runtime_dir, "cli")
                    .await
                    .ok()
                    .and_then(|mut c| {
                        let rt = tokio::runtime::Handle::current();
                        tokio::task::block_in_place(|| {
                            rt.block_on(c.call("orchestrator.status", json!({})))
                        })
                        .ok()
                    })
                    .and_then(|v| v["result"]["harness"].as_str().map(String::from));
                let installed_count = detected.iter().filter(|h| h.installed).count();
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "orchestrator_harness": active_orch,
                            "installed_count": installed_count,
                            "harnesses": detected,
                        }))?
                    );
                } else {
                    println!(
                        "Detected coding harnesses ({installed_count}/{} installed){}:",
                        detected.len(),
                        active_orch
                            .as_deref()
                            .map(|h| format!(" · active orchestrator: {h}"))
                            .unwrap_or_default()
                    );
                    for h in &detected {
                        let mark = if h.installed { "✓" } else { "·" };
                        let path = h.binary_path.as_deref().unwrap_or("not found");
                        let caps = if h.installed {
                            format!(
                                " [orch, pty, headless{}{}]",
                                if h.supports_json_metrics { ", json" } else { "" },
                                if h.supports_resume { ", resume" } else { "" }
                            )
                        } else {
                            String::new()
                        };
                        println!("  {mark} {:<14} {path}{caps}", h.provider);
                    }
                }
                return Ok(());
            }
            let mut client = ControlClient::connect_and_auth_cli(&runtime_dir, "cli").await?;
            let resp = match action {
                HarnessAction::List => client.call("harness.list", json!({})).await?,
                HarnessAction::Detect => unreachable!(),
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
            print_rpc_response(&resp)?;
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
        let mut buf = Vec::new();
        std::io::Read::take(std::io::stdin(), 5 * 1024 * 1024 + 1).read_to_end(&mut buf)?;
        if buf.len() > 5 * 1024 * 1024 {
            return Err("bundle YAML from stdin exceeded 5 MiB limit".into());
        }
        return Ok(vec![("stdin".to_string(), String::from_utf8(buf)?)]);
    }
    if source.starts_with("https://") || source.starts_with("http://") {
        if source.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err("bundle URL contains illegal whitespace or control characters".into());
        }
        let rest = source
            .strip_prefix("https://")
            .or_else(|| source.strip_prefix("http://"))
            .unwrap_or("");
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return Err("bundle URL must have a non-empty host and no userinfo ('@')".into());
        }
        let default_port = if source.starts_with("https://") { 443 } else { 80 };
        let (raw_host, port_num): (&str, u16) = if let Some(after_lb) = authority.strip_prefix('[')
        {
            let Some((h, tail)) = after_lb.split_once(']') else {
                return Err("malformed IPv6 host in bundle URL".into());
            };
            let p = if let Some(ps) = tail.strip_prefix(':') {
                ps.parse::<u16>()
                    .map_err(|_| "invalid port in bundle URL")?
            } else if tail.is_empty() {
                default_port
            } else {
                return Err("malformed IPv6 authority in bundle URL".into());
            };
            (h, p)
        } else if let Some((h, ps)) = authority.rsplit_once(':') {
            let p = ps
                .parse::<u16>()
                .map_err(|_| "invalid port in bundle URL")?;
            (h, p)
        } else {
            (authority, default_port)
        };
        let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
        let is_blocked_ip = |ip: std::net::IpAddr| -> bool {
            let is_blocked_v4 = |v4: std::net::Ipv4Addr| -> bool {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
                    || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
            };
            match ip {
                std::net::IpAddr::V4(v4) => is_blocked_v4(v4),
                std::net::IpAddr::V6(v6) => {
                    if let Some(m) = v6.to_ipv4_mapped() {
                        return is_blocked_v4(m);
                    }
                    let segs = v6.segments();
                    if segs[0..6] == [0; 6] && !(segs[6] == 0 && segs[7] <= 1) {
                        let compat = std::net::Ipv4Addr::new(
                            (segs[6] >> 8) as u8,
                            (segs[6] & 0xff) as u8,
                            (segs[7] >> 8) as u8,
                            (segs[7] & 0xff) as u8,
                        );
                        if is_blocked_v4(compat) {
                            return true;
                        }
                    }
                    v6.is_loopback()
                        || v6.is_unspecified()
                        || v6.is_multicast()
                        || (segs[0] & 0xfe00) == 0xfc00
                        || (segs[0] & 0xffc0) == 0xfe80
                }
            }
        };
        if host.is_empty()
            || host == "localhost"
            || host == "metadata.google.internal"
            || host.parse::<std::net::IpAddr>().ok().is_some_and(is_blocked_ip)
        {
            return Err(format!(
                "refusing to fetch remote bundle from local/private/metadata host '{host}'"
            )
            .into());
        }
        let resolved: Vec<std::net::SocketAddr> =
            std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port_num))
                .map_err(|e| format!("DNS resolution failed for bundle host '{host}': {e}"))?
                .collect();
        if resolved.is_empty() {
            return Err(format!("DNS resolution returned no addresses for bundle host '{host}'").into());
        }
        if resolved.iter().any(|sa| is_blocked_ip(sa.ip())) {
            return Err(format!(
                "refusing to fetch remote bundle: '{host}' resolved to private/loopback/metadata IP"
            )
            .into());
        }
        let mut curl_cmd = Command::new("curl");
        curl_cmd.args([
            "-fsSg",
            "--proto",
            "=https,http",
            "--max-time",
            "20",
            "--max-filesize",
            "5242880",
        ]);
        if host.parse::<std::net::IpAddr>().is_err() {
            let pinned_ip = match resolved[0].ip() {
                std::net::IpAddr::V4(v4) => v4.to_string(),
                std::net::IpAddr::V6(v6) => format!("[{v6}]"),
            };
            curl_cmd.args(["--resolve", &format!("{raw_host}:{port_num}:{pinned_ip}")]);
        }
        let mut child = curl_cmd
            .args(["--", source])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut stdout_bytes = Vec::new();
        if let Some(out_stream) = child.stdout.take() {
            std::io::Read::take(out_stream, 5 * 1024 * 1024 + 1)
                .read_to_end(&mut stdout_bytes)?;
        }
        if stdout_bytes.len() > 5 * 1024 * 1024 {
            let _ = child.kill();
            let _ = child.wait();
            return Err("remote bundle exceeded 5 MiB limit".into());
        }
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("failed to fetch bundle from '{source}' (exit {status})").into());
        }
        let yaml = String::from_utf8(stdout_bytes)?;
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

/// Return an error (causing a non-zero process exit code) when a JSON-RPC
/// response carries a non-null `"error"` payload.
fn check_rpc_error(resp: &Value) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| err.as_str())
            .filter(|m| !m.is_empty())
            .unwrap_or("JSON-RPC error");
        return Err(msg.into());
    }
    Ok(())
}

/// Print a JSON-RPC response to stdout (preserving `--json` machine-readable output)
/// and return an error (exit status 1) if the response contains a non-null `"error"` object.
fn print_msg_batch_human(resp: &Value, heading: &str) -> Result<(), Box<dyn std::error::Error>> {
    check_rpc_error(resp)?;
    let res = resp.get("result").unwrap_or(resp);
    let msgs = res["messages"].as_array().cloned().unwrap_or_default();
    let seat_label = res["seat_name"]
        .as_str()
        .or_else(|| res["seat_id"].as_str())
        .unwrap_or("seat");
    if msgs.is_empty() {
        if res["all_peers_offline"].as_bool().unwrap_or(false) {
            println!("{heading} ({seat_label}): 0 messages (all teammates have gone offline)");
        } else if res["peer_offline"].as_bool().unwrap_or(false) {
            println!("{heading} ({seat_label}): 0 messages (watched teammate is offline)");
        } else if res["timed_out"].as_bool().unwrap_or(false) {
            println!(
                "{heading} ({seat_label}): 0 messages (timed out after {} ms)",
                res["wait_ms"].as_u64().unwrap_or(0)
            );
        } else {
            println!("{heading} ({seat_label}): 0 unread messages");
        }
        if let Some(other) = res["other_lanes_unread"].as_array().filter(|a| !a.is_empty()) {
            let names: Vec<String> = other
                .iter()
                .map(|l| {
                    format!(
                        "{} ({})",
                        l["lane"].as_str().unwrap_or(""),
                        l["count"].as_u64().unwrap_or(0)
                    )
                })
                .collect();
            println!(
                "Notice: unread message(s) waiting in OTHER lanes: {} — run `lattice msg inbox --ack` to read.",
                names.join(", ")
            );
        }
        return Ok(());
    }
    println!("{heading} ({seat_label}) — {} message(s):", msgs.len());
    for m in &msgs {
        let from_name = m["from_name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| m["from_seat"].as_str())
            .unwrap_or("teammate");
        let mid = m["msg_id"].as_str().unwrap_or("");
        let lane = m["lane"]
            .as_str()
            .or_else(|| m["payload"]["_lane"].as_str())
            .unwrap_or("default");
        let subj = m["subject"].as_str().unwrap_or("");
        let body = m["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| m["payload"].to_string());
        if !subj.is_empty() {
            println!("  [{lane}] from {from_name} (id={mid} | subject={subj}):");
        } else {
            println!("  [{lane}] from {from_name} (id={mid}):");
        }
        for line in body.lines() {
            println!("    {line}");
        }
        println!("    -> Reply: lattice msg reply {mid} \"<your reply>\"");
    }
    if let Some(other) = res["other_lanes_unread"].as_array().filter(|a| !a.is_empty()) {
        let names: Vec<String> = other
            .iter()
            .map(|l| {
                format!(
                    "{} ({})",
                    l["lane"].as_str().unwrap_or(""),
                    l["count"].as_u64().unwrap_or(0)
                )
            })
            .collect();
        println!("Other unread lanes waiting: {}", names.join(", "));
    }
    Ok(())
}

fn print_rpc_response(resp: &Value) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", serde_json::to_string_pretty(resp)?);
    check_rpc_error(resp)
}

fn print_session_rpc_result(resp: &Value) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(err) = resp.get("error").filter(|e| !e.is_null()) {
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

fn normalize_remote_machine(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .map(String::from)
}

fn split_peer_queue_target(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let p_low = prefix.trim().to_ascii_lowercase();
        let is_local_ns = matches!(p_low.as_str(), "agent" | "run" | "seat");
        if !is_local_ns && !p_low.is_empty() && !rest.trim().is_empty() {
            return (Some(prefix.trim().to_string()), rest.trim().to_string());
        }
    }
    (None, trimmed.to_string())
}

fn lookup_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for part in path.split('.') {
        let p = part.trim();
        if p.is_empty() {
            return None;
        }
        cur = match cur {
            Value::Object(map) => map.get(p)?,
            Value::Array(arr) => arr.get(p.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn render_simple_template(template: &str, payload: &Value, job: &Value) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = after_start[..end].trim();
        let resolved = lookup_dot_path(payload, key)
            .or_else(|| lookup_dot_path(job, key));
        match resolved {
            Some(Value::String(s)) => out.push_str(s),
            Some(Value::Null) | None => {}
            Some(other) => out.push_str(&other.to_string()),
        }
        rest = &after_start[end + 2..];
    }
    out.push_str(rest);
    out
}

fn decode_http_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response (missing CRLFCRLF header terminator)".to_string());
    };
    let header_str = std::str::from_utf8(&raw[..pos])
        .map_err(|_| "non-UTF8 HTTP response headers".to_string())?;
    let is_chunked = header_str.lines().any(|line| {
        if let Some((k, v)) = line.split_once(':') {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        } else {
            false
        }
    });
    let body = &raw[pos + 4..];
    if !is_chunked {
        return Ok(body.to_vec());
    }

    let mut out = Vec::with_capacity(body.len());
    let mut idx = 0usize;
    while idx < body.len() {
        let Some(line_rel) = body[idx..].windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunked HTTP response size line".to_string());
        };
        let size_line = std::str::from_utf8(&body[idx..idx + line_rel])
            .map_err(|_| "invalid UTF-8 in chunk size".to_string())?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid hex chunk size '{hex_part}'"))?;
        idx += line_rel + 2;
        if chunk_len == 0 {
            break;
        }
        if idx + chunk_len > body.len() {
            return Err("truncated chunked HTTP response payload".to_string());
        }
        out.extend_from_slice(&body[idx..idx + chunk_len]);
        idx += chunk_len;
        if body.get(idx..idx + 2) != Some(b"\r\n") {
            return Err("malformed chunked HTTP response (missing trailing CRLF)".to_string());
        }
        idx += 2;
    }
    Ok(out)
}

fn decode_http_status_and_body(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response (missing CRLFCRLF header terminator)".to_string());
    };
    let header_str = std::str::from_utf8(&raw[..pos])
        .map_err(|_| "non-UTF8 HTTP response headers".to_string())?;
    let status = header_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "malformed HTTP status line".to_string())?;
    let body = decode_http_body(raw)?;
    Ok((status, body))
}

enum HubMtlsAttemptError {
    /// Failed before any HTTP response bytes were received (TLS material load, TCP connect,
    /// TLS 1.3 handshake, or post-handshake TLS alert before HTTP response).
    /// Safe to fall back to primary loopback transport when `!fail_closed`.
    HandshakeOrConnect(String),
    /// Non-handshake failure after connection/response start (e.g., response timeout).
    Other(String),
}

async fn hub_http_send_plain(
    web_port: u16,
    method: &str,
    path: &str,
    payload: &[u8],
    max_bytes: usize,
    read_timeout: std::time::Duration,
) -> Result<(String, Vec<u8>), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let addr = format!("127.0.0.1:{web_port}");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut stream = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    .map_err(|_| format!("timed out connecting to Lattice Hub at {addr}"))??;

    stream.write_all(req.as_bytes()).await?;
    if !payload.is_empty() {
        stream.write_all(payload).await?;
    }
    stream.flush().await?;
    let mut raw = Vec::new();
    tokio::time::timeout(
        read_timeout,
        stream
            .take((max_bytes + 1) as u64)
            .read_to_end(&mut raw),
    )
    .await
    .map_err(|_| format!("timed out waiting for Hub response on {path}"))??;
    Ok((addr, raw))
}

async fn hub_http_send_mtls(
    target_port: u16,
    method: &str,
    path: &str,
    payload: &[u8],
    max_bytes: usize,
    tls_dir_override: Option<&Path>,
    read_timeout: std::time::Duration,
) -> Result<(String, Vec<u8>), HubMtlsAttemptError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let addr = format!("127.0.0.1:{target_port}");
    let (ca, cert, key) = lattice_ipc::tls::load_client_pem_triplet(tls_dir_override, "cli")
        .map_err(|e| {
            HubMtlsAttemptError::HandshakeOrConnect(format!("mTLS client PEM load failed: {e}"))
        })?;
    let tls_cfg = lattice_ipc::tls::build_mtls_client_config(&ca, &cert, &key).map_err(|e| {
        HubMtlsAttemptError::HandshakeOrConnect(format!("mTLS client config build failed: {e}"))
    })?;

    let tcp = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    .map_err(|_| {
        HubMtlsAttemptError::HandshakeOrConnect(format!(
            "timed out connecting to Lattice Hub mTLS listener at {addr}"
        ))
    })?
    .map_err(|e| {
        HubMtlsAttemptError::HandshakeOrConnect(format!("TCP connect to {addr} failed: {e}"))
    })?;

    let connector = tokio_rustls::TlsConnector::from(tls_cfg);
    let server_name = rustls_pki_types::ServerName::try_from("localhost").map_err(|_| {
        HubMtlsAttemptError::HandshakeOrConnect("invalid TLS ServerName 'localhost'".into())
    })?;
    let mut tls_stream = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        connector.connect(server_name, tcp),
    )
    .await
    .map_err(|_| {
        HubMtlsAttemptError::HandshakeOrConnect(format!(
            "timed out during TLS 1.3 mTLS handshake with {addr}"
        ))
    })?
    .map_err(|e| HubMtlsAttemptError::HandshakeOrConnect(format!("{e}")))?;

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    if let Err(e) = tls_stream.write_all(req.as_bytes()).await {
        return Err(HubMtlsAttemptError::HandshakeOrConnect(format!(
            "TLS write failed: {e}"
        )));
    }
    if !payload.is_empty()
        && let Err(e) = tls_stream.write_all(payload).await
    {
        return Err(HubMtlsAttemptError::HandshakeOrConnect(format!(
            "TLS payload write failed: {e}"
        )));
    }
    if let Err(e) = tls_stream.flush().await {
        return Err(HubMtlsAttemptError::HandshakeOrConnect(format!(
            "TLS flush failed: {e}"
        )));
    }

    let mut raw = Vec::new();
    match tokio::time::timeout(
        read_timeout,
        tls_stream
            .take((max_bytes + 1) as u64)
            .read_to_end(&mut raw),
    )
    .await
    {
        Ok(Ok(_)) => {
            if raw.is_empty() {
                return Err(HubMtlsAttemptError::HandshakeOrConnect(format!(
                    "TLS connection to {addr} closed without HTTP response (possible client certificate alert)"
                )));
            }
            Ok((addr, raw))
        }
        Ok(Err(e)) if raw.is_empty() => {
            // In TLS 1.3, post-handshake client-auth alerts arrive on the first read.
            Err(HubMtlsAttemptError::HandshakeOrConnect(format!("{e}")))
        }
        Ok(Err(e)) => Err(HubMtlsAttemptError::Other(e.to_string())),
        Err(_) => Err(HubMtlsAttemptError::Other(format!(
            "timed out waiting for mTLS Hub response on {path}"
        ))),
    }
}

async fn hub_http_request_json_with_tls(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    tls_dir_override: Option<&Path>,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    hub_http_request_json_with_tls_and_timeout(
        runtime_dir,
        web_port,
        method,
        path,
        body,
        tls_dir_override,
        std::time::Duration::from_secs(35),
    )
    .await
}

async fn hub_http_request_json_with_tls_and_timeout(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    tls_dir_override: Option<&Path>,
    read_timeout: std::time::Duration,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    const MAX_RPC_HTTP_BYTES: usize = 32 * 1024 * 1024;

    if !matches!(method, "GET" | "POST" | "PATCH" | "PUT" | "DELETE") {
        return Err(format!("unsupported HTTP method '{method}'").into());
    }
    if !path.starts_with('/')
        || path.contains('\r')
        || path.contains('\n')
        || path.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(format!("invalid HTTP request path '{path}'").into());
    }

    let disc = lattice_ipc::tls::load_mtls_discovery(runtime_dir);
    let env_enabled = lattice_ipc::tls::mtls_env_enabled();
    let env_required = lattice_ipc::tls::mtls_env_required();
    let disc_web_mtls = disc
        .as_ref()
        .and_then(|d| if d.enabled { d.web_mtls_port } else { None })
        .filter(|&p| p > 0);
    let disc_required = disc.as_ref().map(|d| d.required).unwrap_or(false);
    let fail_closed = env_required || disc_required;
    let use_mtls = disc_web_mtls.is_some() || env_enabled || fail_closed;

    let mtls_target_port = if use_mtls {
        disc_web_mtls
            .or_else(|| {
                std::env::var("LATTICE_WEB_MTLS_PORT")
                    .ok()
                    .and_then(|s| s.trim().parse::<u16>().ok())
                    .filter(|&p| p > 0)
            })
            .or_else(|| if env_enabled { Some(web_port) } else { None })
    } else {
        None
    };

    let payload = body.unwrap_or(&[]);
    let (addr, raw) = if use_mtls {
        match mtls_target_port {
            Some(target_port) => {
                match hub_http_send_mtls(
                    target_port,
                    method,
                    path,
                    payload,
                    MAX_RPC_HTTP_BYTES,
                    tls_dir_override,
                    read_timeout,
                )
                .await
                {
                    Ok(res) => res,
                    Err(HubMtlsAttemptError::HandshakeOrConnect(reason)) => {
                        if fail_closed {
                            return Err(format!(
                                "mTLS is required (fail-closed) and handshake with 127.0.0.1:{target_port} failed: {reason}"
                            )
                            .into());
                        }
                        eprintln!(
                            "warning: mTLS handshake failed ({reason}); falling back to primary transport (127.0.0.1:{web_port})"
                        );
                        hub_http_send_plain(
                            web_port,
                            method,
                            path,
                            payload,
                            MAX_RPC_HTTP_BYTES,
                            read_timeout,
                        )
                        .await?
                    }
                    Err(HubMtlsAttemptError::Other(err)) => return Err(err.into()),
                }
            }
            None => {
                if fail_closed {
                    return Err(
                        "mTLS is required but Hub web_mtls_port is not advertised in mtls.json"
                            .into(),
                    );
                }
                eprintln!(
                    "warning: mTLS handshake failed (Hub web_mtls_port is not advertised in mtls.json); falling back to primary transport (127.0.0.1:{web_port})"
                );
                hub_http_send_plain(
                    web_port,
                    method,
                    path,
                    payload,
                    MAX_RPC_HTTP_BYTES,
                    read_timeout,
                )
                .await?
            }
        }
    } else {
        hub_http_send_plain(
            web_port,
            method,
            path,
            payload,
            MAX_RPC_HTTP_BYTES,
            read_timeout,
        )
        .await?
    };

    if raw.len() > MAX_RPC_HTTP_BYTES {
        return Err(format!("remote RPC response exceeded {MAX_RPC_HTTP_BYTES} byte limit").into());
    }
    let (status, decoded) = decode_http_status_and_body(&raw)
        .map_err(|e| format!("HTTP decode failed from {addr}{path}: {e}"))?;
    if decoded.is_empty() {
        return Ok((
            status,
            json!({
                "ok": (200..300).contains(&status),
                "status": status,
            }),
        ));
    }
    let parsed: Value = serde_json::from_slice(&decoded).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "status": status,
            "error": String::from_utf8_lossy(&decoded).trim().to_string(),
        })
    });
    Ok((status, parsed))
}

async fn hub_http_request_json(
    runtime_dir: &Path,
    web_port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    hub_http_request_json_with_tls(runtime_dir, web_port, method, path, body, None).await
}

async fn hub_http_post_json(
    runtime_dir: &Path,
    web_port: u16,
    path: &str,
    body: &[u8],
) -> Result<Value, Box<dyn std::error::Error>> {
    let (_, parsed) = hub_http_request_json(runtime_dir, web_port, "POST", path, Some(body)).await?;
    Ok(parsed)
}

struct MtlsCertBundlePem {
    ca_pem: String,
    cert_pem: String,
    key_pem: ZeroizingString,
}

fn read_mtls_pem_bytes_128k(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to read symlink: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > MAX_MTLS_UPLOAD_PEM_BYTES {
        return Err(format!(
            "file {} exceeds 128 KiB mTLS PEM limit ({} > {} bytes)",
            path.display(),
            meta.len(),
            MAX_MTLS_UPLOAD_PEM_BYTES
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_MTLS_UPLOAD_PEM_BYTES {
        return Err(format!(
            "file {} exceeds 128 KiB mTLS PEM limit",
            path.display()
        ));
    }
    Ok(bytes)
}

fn load_optional_mtls_cert_bundle(
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    flag_prefix: &str,
) -> Result<Option<MtlsCertBundlePem>, String> {
    match (ca, cert, key) {
        (None, None, None) => Ok(None),
        (Some(ca_p), Some(cert_p), Some(key_p)) => {
            let ca_bytes = read_mtls_pem_bytes_128k(ca_p)?;
            let ca_pem = String::from_utf8(ca_bytes)
                .map_err(|_| format!("{} is not valid UTF-8 PEM", ca_p.display()))?;
            let cert_bytes = read_mtls_pem_bytes_128k(cert_p)?;
            let cert_pem = String::from_utf8(cert_bytes)
                .map_err(|_| format!("{} is not valid UTF-8 PEM", cert_p.display()))?;
            let key_bytes = ZeroizingBytes(read_mtls_pem_bytes_128k(key_p)?);
            let key_pem = ZeroizingString::new(
                std::str::from_utf8(key_bytes.as_slice())
                    .map_err(|_| format!("{} is not valid UTF-8 PEM", key_p.display()))?
                    .to_string(),
            );
            drop(key_bytes);
            Ok(Some(MtlsCertBundlePem {
                ca_pem,
                cert_pem,
                key_pem,
            }))
        }
        _ => Err(format!(
            "must supply all three of --{flag_prefix}ca, --{flag_prefix}cert, and --{flag_prefix}key together"
        )),
    }
}

fn validate_machine_id_segment(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty()
        || id.len() > 128
        || id == "."
        || id == ".."
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid machine id '{raw}': expected 'local' or ASCII [A-Za-z0-9._-]"
        ));
    }
    Ok(id.to_string())
}

fn validate_mtls_port(port: u16) -> Result<u16, String> {
    if port < 1024 || port == 22 {
        return Err(format!(
            "invalid mTLS port {port}: must be between 1024 and 65535 (and not 22)"
        ));
    }
    Ok(port)
}

fn validate_mtls_server_name(raw: &str) -> Result<String, String> {
    let sn = raw.trim();
    if sn.is_empty()
        || sn.len() > 253
        || !sn
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid mTLS server name '{raw}': expected DNS hostname [A-Za-z0-9._-]"
        ));
    }
    Ok(sn.to_string())
}

fn normalize_sha256_fingerprint(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "invalid mTLS fingerprint: expected 64-hex SHA-256 certificate fingerprint".to_string(),
        );
    }
    Ok(cleaned)
}

fn der_cert_to_pem(der: &[u8]) -> String {
    let b64 = tui_clipboard::base64_encode(der);
    let mut out = String::with_capacity(b64.len() + 64);
    out.push_str("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

fn format_cipher_suite_name(suite: rustls::CipherSuite) -> String {
    match suite {
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384 => "TLS_AES_256_GCM_SHA384".to_string(),
        rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => {
            "TLS_CHACHA20_POLY1305_SHA256".to_string()
        }
        rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 => "TLS_AES_128_GCM_SHA256".to_string(),
        other => format!("{other:?}"),
    }
}

fn format_named_group_name(group: rustls::NamedGroup) -> String {
    match group {
        rustls::NamedGroup::X25519MLKEM768 => "X25519MLKEM768".to_string(),
        rustls::NamedGroup::X25519 => "X25519".to_string(),
        rustls::NamedGroup::secp256r1 => "secp256r1".to_string(),
        rustls::NamedGroup::secp384r1 => "secp384r1".to_string(),
        other => format!("{other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_machine_add_mtls_body(
    label: &str,
    ssh: Option<&str>,
    tailcat: Option<&str>,
    remote_port: u16,
    mtls: bool,
    mtls_port: Option<u16>,
    mtls_ca: Option<&Path>,
    mtls_cert: Option<&Path>,
    mtls_key: Option<&Path>,
    mtls_server_name: Option<&str>,
    mtls_fingerprint: Option<&str>,
    derp_mode: Option<&str>,
    derp_server: Option<&str>,
) -> Result<ZeroizingBytes, String> {
    let mut obj = Map::new();
    obj.insert("label".to_string(), json!(label));
    if let Some(tc_addr) = tailcat {
        obj.insert("mode".to_string(), json!("tailcat"));
        obj.insert("tailcat".to_string(), json!(tc_addr));
    } else if let Some(ssh_host) = ssh {
        obj.insert("mode".to_string(), json!("ssh"));
        obj.insert("ssh".to_string(), json!(ssh_host));
    } else {
        return Err("specify either --ssh <user@host> or --tailcat <tc-addr>".to_string());
    }
    obj.insert("remote_port".to_string(), json!(remote_port));
    if let Some(dm) = derp_mode.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = lattice_tailcat::DerpMode::parse(dm)?;
        obj.insert("derp_mode".to_string(), json!(parsed.as_str()));
    }
    if let Some(ds) = derp_server.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("derp_server".to_string(), json!(ds));
    }

    let bundle = load_optional_mtls_cert_bundle(mtls_ca, mtls_cert, mtls_key, "mtls-")?;
    if mtls || bundle.is_some() {
        obj.insert("mtls".to_string(), json!(true));
    }
    if let Some(p) = mtls_port {
        obj.insert("mtls_port".to_string(), json!(validate_mtls_port(p)?));
    }
    if let Some(sn) = mtls_server_name {
        obj.insert(
            "mtls_server_name".to_string(),
            json!(validate_mtls_server_name(sn)?),
        );
    }
    if let Some(fp) = mtls_fingerprint {
        obj.insert(
            "mtls_fingerprint".to_string(),
            json!(normalize_sha256_fingerprint(fp)?),
        );
    }
    if let Some(b) = bundle {
        obj.insert(
            "mtls_certs".to_string(),
            json!({
                "ca_pem": b.ca_pem,
                "cert_pem": b.cert_pem,
                "key_pem": b.key_pem.as_str(),
            }),
        );
        drop(b);
    }

    let bytes = ZeroizingBytes(
        serde_json::to_vec(&Value::Object(obj))
            .map_err(|e| format!("failed to serialize machine payload: {e}"))?,
    );
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
async fn run_hub_machine_add_mtls(
    runtime_dir: &Path,
    web_port: u16,
    label: &str,
    ssh: Option<&str>,
    tailcat: Option<&str>,
    remote_port: u16,
    mtls: bool,
    mtls_port: Option<u16>,
    mtls_ca: Option<&Path>,
    mtls_cert: Option<&Path>,
    mtls_key: Option<&Path>,
    mtls_server_name: Option<&str>,
    mtls_fingerprint: Option<&str>,
    derp_mode: Option<&str>,
    derp_server: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let body = build_machine_add_mtls_body(
        label,
        ssh,
        tailcat,
        remote_port,
        mtls,
        mtls_port,
        mtls_ca,
        mtls_cert,
        mtls_key,
        mtls_server_name,
        mtls_fingerprint,
        derp_mode,
        derp_server,
    )?;
    let (status, resp) =
        hub_http_request_json(runtime_dir, web_port, "POST", "/api/machines", Some(body.as_slice()))
            .await?;
    drop(body);
    if status >= 400 {
        let msg = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("failed to add machine");
        return Err(format!("POST /api/machines failed (HTTP {status}): {msg}").into());
    }
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
fn run_hub_machine_add_mtls_sync(
    runtime_dir: &Path,
    web_port: u16,
    label: &str,
    ssh: Option<&str>,
    tailcat: Option<&str>,
    remote_port: u16,
    mtls: bool,
    mtls_port: Option<u16>,
    mtls_ca: Option<&Path>,
    mtls_cert: Option<&Path>,
    mtls_key: Option<&Path>,
    mtls_server_name: Option<&str>,
    mtls_fingerprint: Option<&str>,
    derp_mode: Option<&str>,
    derp_server: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_hub_machine_add_mtls(
        runtime_dir,
        web_port,
        label,
        ssh,
        tailcat,
        remote_port,
        mtls,
        mtls_port,
        mtls_ca,
        mtls_cert,
        mtls_key,
        mtls_server_name,
        mtls_fingerprint,
        derp_mode,
        derp_server,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_machine_mtls_patch_body(
    enable: bool,
    disable: bool,
    port: Option<u16>,
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    server_name: Option<&str>,
    fingerprint: Option<&str>,
    clear_certs: bool,
) -> Result<ZeroizingBytes, String> {
    if enable && disable {
        return Err("cannot specify both --enable and --disable".to_string());
    }
    let bundle = load_optional_mtls_cert_bundle(ca, cert, key, "")?;
    if clear_certs && bundle.is_some() {
        return Err("cannot specify --clear-certs together with --ca/--cert/--key".to_string());
    }

    let mut obj = Map::new();
    if enable {
        obj.insert("mtls".to_string(), json!(true));
    } else if disable {
        obj.insert("mtls".to_string(), json!(false));
    }
    if let Some(p) = port {
        obj.insert("mtls_port".to_string(), json!(validate_mtls_port(p)?));
    }
    if let Some(sn) = server_name {
        obj.insert(
            "mtls_server_name".to_string(),
            json!(validate_mtls_server_name(sn)?),
        );
    }
    if let Some(fp) = fingerprint {
        obj.insert(
            "mtls_fingerprint".to_string(),
            json!(normalize_sha256_fingerprint(fp)?),
        );
    }
    if let Some(b) = bundle {
        obj.insert(
            "mtls_certs".to_string(),
            json!({
                "ca_pem": b.ca_pem,
                "cert_pem": b.cert_pem,
                "key_pem": b.key_pem.as_str(),
            }),
        );
        drop(b);
    }
    if clear_certs {
        obj.insert("mtls_clear_certs".to_string(), json!(true));
    }
    if obj.is_empty() {
        return Err(
            "specify at least one mTLS option (--enable, --disable, --port, --ca/--cert/--key, --server-name, --fingerprint, or --clear-certs)"
                .to_string(),
        );
    }
    let bytes = ZeroizingBytes(
        serde_json::to_vec(&Value::Object(obj))
            .map_err(|e| format!("failed to serialize mTLS patch payload: {e}"))?,
    );
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
async fn run_hub_machine_mtls_patch(
    runtime_dir: &Path,
    web_port: u16,
    id: &str,
    enable: bool,
    disable: bool,
    port: Option<u16>,
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    server_name: Option<&str>,
    fingerprint: Option<&str>,
    clear_certs: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let clean_id = validate_machine_id_segment(id)?;
    let body = build_machine_mtls_patch_body(
        enable,
        disable,
        port,
        ca,
        cert,
        key,
        server_name,
        fingerprint,
        clear_certs,
    )?;
    let path = format!("/api/machines/{clean_id}");
    let (status, resp) =
        hub_http_request_json(runtime_dir, web_port, "PATCH", &path, Some(body.as_slice()))
            .await?;
    drop(body);
    if status >= 400 {
        let msg = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("failed to update machine mTLS settings");
        return Err(format!("PATCH {path} failed (HTTP {status}): {msg}").into());
    }
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
fn run_hub_machine_mtls_patch_sync(
    runtime_dir: &Path,
    web_port: u16,
    id: &str,
    enable: bool,
    disable: bool,
    port: Option<u16>,
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    server_name: Option<&str>,
    fingerprint: Option<&str>,
    clear_certs: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_hub_machine_mtls_patch(
        runtime_dir,
        web_port,
        id,
        enable,
        disable,
        port,
        ca,
        cert,
        key,
        server_name,
        fingerprint,
        clear_certs,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_hub_machine_test_mtls(
    runtime_dir: &Path,
    web_port: u16,
    id: &str,
    port: Option<u16>,
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    server_name: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let clean_id = validate_machine_id_segment(id)?;
    let bundle = load_optional_mtls_cert_bundle(ca, cert, key, "")?;
    let mut obj = Map::new();
    if let Some(p) = port {
        if p == 0 {
            return Err("invalid --port 0: must be 1-65535".into());
        }
        obj.insert("port".to_string(), json!(p));
    }
    if let Some(sn) = server_name {
        obj.insert(
            "server_name".to_string(),
            json!(validate_mtls_server_name(sn)?),
        );
    }
    if let Some(fp) = fingerprint {
        obj.insert(
            "fingerprint".to_string(),
            json!(normalize_sha256_fingerprint(fp)?),
        );
    }
    if let Some(b) = bundle {
        obj.insert("ca_pem".to_string(), json!(b.ca_pem));
        obj.insert("cert_pem".to_string(), json!(b.cert_pem));
        obj.insert("key_pem".to_string(), json!(b.key_pem.as_str()));
        drop(b);
    }
    let body = ZeroizingBytes(serde_json::to_vec(&Value::Object(obj))?);
    let path = format!("/api/machines/{clean_id}/test-mtls");
    let (status, mut resp) =
        hub_http_request_json(runtime_dir, web_port, "POST", &path, Some(body.as_slice())).await?;
    drop(body);
    if status >= 400
        && let Some(map) = resp.as_object_mut()
    {
        map.entry("ok".to_string()).or_insert(Value::Bool(false));
        map.entry("status".to_string()).or_insert(json!(status));
    }
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
fn run_hub_machine_test_mtls_sync(
    runtime_dir: &Path,
    web_port: u16,
    id: &str,
    port: Option<u16>,
    ca: Option<&Path>,
    cert: Option<&Path>,
    key: Option<&Path>,
    server_name: Option<&str>,
    fingerprint: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_hub_machine_test_mtls(
        runtime_dir,
        web_port,
        id,
        port,
        ca,
        cert,
        key,
        server_name,
        fingerprint,
    ))
}

struct DirectMtlsTestOpts {
    host: String,
    port: u16,
    fallback_port: Option<u16>,
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    dir: Option<PathBuf>,
    server_name: Option<String>,
    fingerprint: Option<String>,
    pqc_required: bool,
}

async fn probe_primary_fallback_http(host: &str, port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if port == 0 {
        return false;
    }
    let Ok(Ok(mut stream)) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    else {
        return false;
    };
    let req = format!("GET /api/health HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    if tokio::time::timeout(
        std::time::Duration::from_secs(2),
        stream.write_all(req.as_bytes()),
    )
    .await
    .is_err()
    {
        return false;
    }
    let _ = stream.flush().await;
    let mut buf = [0u8; 512];
    match tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => {
            let head = String::from_utf8_lossy(&buf[..n]);
            let status_code = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok());
            matches!(status_code, Some(200..=299 | 401 | 403))
        }
        _ => false,
    }
}

async fn probe_direct_fallback_status(
    host: &str,
    probe_fallback_port: Option<u16>,
    effective_pqc_required: bool,
    mtls_required: bool,
) -> (bool, bool, Option<String>) {
    if effective_pqc_required {
        return (false, false, None);
    }
    let Some(fb_port) = probe_fallback_port.filter(|&p| p > 0) else {
        return (false, false, None);
    };
    let healthy = probe_primary_fallback_http(host, fb_port).await;
    // Fail-shut when mTLS is required (default whenever mTLS is ON): fallback is NOT available.
    let fallback_available = healthy && !mtls_required && !lattice_ipc::tls::mtls_env_required();
    (
        healthy,
        fallback_available,
        Some(format!("http://{host}:{fb_port}")),
    )
}

async fn run_direct_mtls_test(
    opts: DirectMtlsTestOpts,
) -> Result<Value, Box<dyn std::error::Error>> {
    use tokio::io::AsyncWriteExt;

    if opts.port == 0 {
        return Err("invalid --port 0: must be 1-65535".into());
    }
    let probe_fallback_port = opts.fallback_port.or_else(|| {
        if opts.port == DEFAULT_MTLS_PORT {
            Some(DEFAULT_LATTICE_PORT)
        } else {
            None
        }
    });
    let expected_fp = match opts.fingerprint.as_deref() {
        Some(raw) => Some(normalize_sha256_fingerprint(raw)?),
        None => None,
    };
    if let Some(ref d) = opts.dir
        && let Ok(meta) = fs::symlink_metadata(d)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to use symlink directory: {}", d.display()).into());
    }

    let (ca_bytes, cert_bytes, key_bytes) =
        if let Some(b) = load_optional_mtls_cert_bundle(
            opts.ca.as_deref(),
            opts.cert.as_deref(),
            opts.key.as_deref(),
            "",
        )? {
            let ca = b.ca_pem.into_bytes();
            let cert = b.cert_pem.into_bytes();
            let key = ZeroizingBytes(b.key_pem.as_str().as_bytes().to_vec());
            (ca, cert, key)
        } else {
            let (ca, cert, key_z) =
                lattice_ipc::tls::load_client_pem_triplet(opts.dir.as_deref(), "cli")
                    .map_err(|e| format!("failed to load mTLS client certificates: {e}"))?;
            let key = ZeroizingBytes(key_z.as_slice().to_vec());
            (ca, cert, key)
        };

    let effective_pqc_required = opts.pqc_required || lattice_ipc::tls::pqc_env_required();
    let effective_mtls_required = !lattice_ipc::tls::mtls_env_required_explicit_false();
    let provider = lattice_ipc::tls::pqc_crypto_provider(effective_pqc_required);
    let client_cfg = lattice_ipc::tls::build_mtls_client_config_with_provider(
        &ca_bytes,
        &cert_bytes,
        key_bytes.as_slice(),
        provider,
    )
    .map_err(|e| format!("failed to build TLS 1.3 mTLS client config: {e}"))?;
    drop(key_bytes);

    let sni_str = match opts.server_name.as_deref() {
        Some(sn) => validate_mtls_server_name(sn)?,
        None => {
            if opts.host == "127.0.0.1" || opts.host == "::1" || opts.host == "localhost" {
                "localhost".to_string()
            } else {
                opts.host.clone()
            }
        }
    };
    let server_name = rustls_pki_types::ServerName::try_from(sni_str.clone())
        .map_err(|e| format!("invalid TLS server name '{sni_str}': {e}"))?;

    let target = format!("{}:{}", opts.host, opts.port);
    let started = std::time::Instant::now();

    let tcp = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect((opts.host.as_str(), opts.port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            let (primary_ok, fallback_available, fallback_transport) =
                probe_direct_fallback_status(
                    &opts.host,
                    probe_fallback_port,
                    effective_pqc_required,
                    effective_mtls_required,
                )
                .await;
            return Ok(json!({
                "ok": false,
                "mode": "direct",
                "target": target,
                "host": opts.host,
                "port": opts.port,
                "server_name": sni_str,
                "pqc_required": effective_pqc_required,
                "latency_ms": started.elapsed().as_millis() as u64,
                "primary_transport_ok": primary_ok,
                "fallback_available": fallback_available,
                "fallback_transport": fallback_transport,
                "error": format!("TCP connect failed: {e}"),
            }));
        }
        Err(_) => {
            let (primary_ok, fallback_available, fallback_transport) =
                probe_direct_fallback_status(
                    &opts.host,
                    probe_fallback_port,
                    effective_pqc_required,
                    effective_mtls_required,
                )
                .await;
            return Ok(json!({
                "ok": false,
                "mode": "direct",
                "target": target,
                "host": opts.host,
                "port": opts.port,
                "server_name": sni_str,
                "pqc_required": effective_pqc_required,
                "latency_ms": started.elapsed().as_millis() as u64,
                "primary_transport_ok": primary_ok,
                "fallback_available": fallback_available,
                "fallback_transport": fallback_transport,
                "error": "TCP connect timed out after 5s",
            }));
        }
    };

    let connector = tokio_rustls::TlsConnector::from(client_cfg);
    let mut tls_stream = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        connector.connect(server_name, tcp),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            let (primary_ok, fallback_available, fallback_transport) =
                probe_direct_fallback_status(
                    &opts.host,
                    probe_fallback_port,
                    effective_pqc_required,
                    effective_mtls_required,
                )
                .await;
            return Ok(json!({
                "ok": false,
                "mode": "direct",
                "target": target,
                "host": opts.host,
                "port": opts.port,
                "server_name": sni_str,
                "pqc_required": effective_pqc_required,
                "latency_ms": started.elapsed().as_millis() as u64,
                "primary_transport_ok": primary_ok,
                "fallback_available": fallback_available,
                "fallback_transport": fallback_transport,
                "error": format!("TLS 1.3 mTLS handshake failed: {e}"),
            }));
        }
        Err(_) => {
            let (primary_ok, fallback_available, fallback_transport) =
                probe_direct_fallback_status(
                    &opts.host,
                    probe_fallback_port,
                    effective_pqc_required,
                    effective_mtls_required,
                )
                .await;
            return Ok(json!({
                "ok": false,
                "mode": "direct",
                "target": target,
                "host": opts.host,
                "port": opts.port,
                "server_name": sni_str,
                "pqc_required": effective_pqc_required,
                "latency_ms": started.elapsed().as_millis() as u64,
                "primary_transport_ok": primary_ok,
                "fallback_available": fallback_available,
                "fallback_transport": fallback_transport,
                "error": "TLS 1.3 mTLS handshake timed out after 5s",
            }));
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    let (_, conn) = tls_stream.get_ref();
    let proto_ver = conn.protocol_version();
    let protocol = match proto_ver {
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3".to_string(),
        Some(other) => format!("{other:?}"),
        None => "unknown".to_string(),
    };
    let cipher = conn
        .negotiated_cipher_suite()
        .map(|s| format_cipher_suite_name(s.suite()))
        .unwrap_or_else(|| "unknown".to_string());
    let kx_group = conn.negotiated_key_exchange_group().map(|g| g.name());
    let key_exchange = kx_group
        .map(format_named_group_name)
        .unwrap_or_else(|| "unknown".to_string());
    let pqc_active = kx_group == Some(rustls::NamedGroup::X25519MLKEM768);

    let (peer_fp, peer_subject, peer_not_after) =
        if let Some(leaf) = conn.peer_certificates().and_then(|c| c.first()) {
            let fp = lattice_core::sha256_hex(leaf.as_ref());
            let pem = der_cert_to_pem(leaf.as_ref());
            let meta = lattice_ipc::x509::inspect_cert_pem(&pem).ok();
            let subject = meta.as_ref().map(|m| m.subject_cn.clone());
            let not_after = meta.as_ref().map(|m| m.not_after_rfc3339.clone());
            (Some(fp), subject, not_after)
        } else {
            (None, None, None)
        };

    let _ = tls_stream.shutdown().await;

    let mut ok = proto_ver == Some(rustls::ProtocolVersion::TLSv1_3);
    let mut err_msg: Option<String> = if !ok {
        Some(format!(
            "expected TLSv1.3 protocol, negotiated {protocol}"
        ))
    } else {
        None
    };

    if ok && effective_pqc_required && !pqc_active {
        ok = false;
        err_msg = Some(format!(
            "hybrid PQC key exchange ({}) required, but peer negotiated {key_exchange}",
            lattice_ipc::tls::PQC_PREFERRED_KX_GROUP
        ));
    }

    let fingerprint_matched = match (&expected_fp, &peer_fp) {
        (Some(exp), Some(actual)) => {
            let matched = lattice_core::constant_time_eq(actual.as_bytes(), exp.as_bytes());
            if !matched && ok {
                ok = false;
                err_msg = Some(format!(
                    "peer certificate SHA-256 fingerprint mismatch (expected {exp}, got {actual})"
                ));
            }
            Some(matched)
        }
        (Some(_), None) => {
            if ok {
                ok = false;
                err_msg = Some("server presented no peer certificate for fingerprint verification".to_string());
            }
            Some(false)
        }
        (None, _) => None,
    };

    let mut out = json!({
        "ok": ok,
        "mode": "direct",
        "target": target,
        "host": opts.host,
        "port": opts.port,
        "server_name": sni_str,
        "protocol": protocol,
        "cipher": cipher,
        "key_exchange": key_exchange,
        "pqc": pqc_active,
        "pqc_required": effective_pqc_required,
        "latency_ms": latency_ms,
        "peer_subject": peer_subject,
        "peer_fingerprint_sha256": peer_fp,
        "peer_not_after": peer_not_after,
        "fingerprint_matched": fingerprint_matched,
        "error": err_msg,
    });
    if !ok {
        let (primary_ok, fallback_available, fallback_transport) =
            probe_direct_fallback_status(
                &opts.host,
                probe_fallback_port,
                effective_pqc_required,
                effective_mtls_required,
            )
            .await;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("mtls_required".into(), json!(effective_mtls_required));
            obj.insert("primary_transport_ok".into(), json!(primary_ok));
            obj.insert("fallback_available".into(), json!(fallback_available));
            obj.insert("fallback_transport".into(), json!(fallback_transport));
        }
    }
    Ok(out)
}

fn print_machine_add_mtls_summary(
    resp: &Value,
    json_mode: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(resp)?);
        return Ok(());
    }
    let id = resp["id"].as_str().unwrap_or("unknown");
    let label = resp["label"].as_str().unwrap_or("");
    let mode = resp["mode"].as_str().unwrap_or("");
    let mtls = resp["mtls"].as_bool().unwrap_or(false);
    println!("Added machine '{label}' ({id})");
    if !mode.is_empty() {
        println!("  mode       : {mode}");
    }
    println!("  mtls       : {}", if mtls { "enabled" } else { "disabled" });
    if let Some(p) = resp["mtls_port"].as_u64() {
        println!("  mtls_port  : {p}");
    }
    if let Some(sn) = resp["mtls_server_name"].as_str() {
        println!("  server_name: {sn}");
    }
    if let Some(fp) = resp["mtls_fingerprint"].as_str() {
        println!("  fingerprint: {fp}");
    }
    Ok(())
}

fn print_machine_mtls_summary(
    id: &str,
    resp: &Value,
    json_mode: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(resp)?);
        return Ok(());
    }
    let machine_id = resp["id"].as_str().unwrap_or(id);
    let label = resp["label"].as_str().unwrap_or("");
    let mtls = resp["mtls"]
        .as_bool()
        .or_else(|| resp["enabled"].as_bool())
        .unwrap_or(false);
    if label.is_empty() {
        println!("Updated mTLS configuration for '{machine_id}'");
    } else {
        println!("Updated mTLS configuration for '{machine_id}' ({label})");
    }
    println!("  mtls        : {}", if mtls { "enabled" } else { "disabled" });
    if let Some(p) = resp["mtls_port"].as_u64() {
        println!("  mtls_port   : {p}");
    }
    if let Some(sn) = resp["mtls_server_name"].as_str() {
        println!("  server_name : {sn}");
    }
    if let Some(fp) = resp["mtls_fingerprint"].as_str() {
        println!("  fingerprint : {fp}");
    }
    if let Some(custom) = resp["mtls_has_custom_certs"]
        .as_bool()
        .or_else(|| resp["has_custom_certs"].as_bool())
    {
        println!(
            "  certs       : {}",
            if custom {
                "custom bundle uploaded"
            } else {
                "host PKI"
            }
        );
    }
    Ok(())
}

fn print_mtls_test_result(
    resp: &Value,
    json_mode: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let ok = resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if json_mode {
        println!("{}", serde_json::to_string_pretty(resp)?);
        return Ok(ok);
    }
    let status = if ok { "PASS" } else { "FAIL" };
    println!("mTLS Connection Test: {status}");
    if let Some(target) = resp["target"]
        .as_str()
        .or_else(|| resp["endpoint"].as_str())
        .or_else(|| resp["machine_id"].as_str())
    {
        println!("  target      : {target}");
    } else if let (Some(h), Some(p)) = (resp["host"].as_str(), resp["port"].as_u64()) {
        println!("  target      : {h}:{p}");
    }
    if let Some(proto) = resp["protocol"]
        .as_str()
        .or_else(|| resp["tls_version"].as_str())
    {
        println!("  protocol    : {proto}");
    }
    if let Some(cipher) = resp["cipher"]
        .as_str()
        .or_else(|| resp["cipher"]["standardName"].as_str())
        .or_else(|| resp["cipher"]["name"].as_str())
    {
        println!("  cipher      : {cipher}");
    }
    let kx = resp["key_exchange"]
        .as_str()
        .or_else(|| resp["kx_group"].as_str())
        .or_else(|| resp["pqc_group"].as_str());
    let pqc = resp["pqc"]
        .as_bool()
        .or_else(|| resp["pqc_active"].as_bool())
        .or_else(|| resp["hybrid_pqc"].as_bool());
    if let Some(kx_str) = kx {
        let tag = match pqc {
            Some(true) => " (hybrid PQC)",
            Some(false) => " (classical)",
            None => "",
        };
        println!("  key_exchange: {kx_str}{tag}");
    } else if let Some(pqc_bool) = pqc {
        println!("  pqc         : {pqc_bool}");
    }
    if let Some(ms) = resp["latency_ms"].as_u64() {
        println!("  latency     : {ms} ms");
    } else if let Some(ms) = resp["latency_ms"].as_f64() {
        println!("  latency     : {ms:.1} ms");
    }
    if let Some(subj) = resp["peer_subject"]
        .as_str()
        .or_else(|| resp["peer_cn"].as_str())
        .or_else(|| resp["peer_cert"]["subject_cn"].as_str())
        .or_else(|| resp["peer"]["subject"].as_str())
    {
        println!("  peer_subject: {subj}");
    }
    if let Some(fp) = resp["peer_fingerprint_sha256"]
        .as_str()
        .or_else(|| resp["peer_fingerprint"].as_str())
        .or_else(|| resp["peer_cert"]["fingerprint_sha256"].as_str())
        .or_else(|| resp["peer"]["fingerprint_sha256"].as_str())
    {
        println!("  fingerprint : {fp}");
    }
    if let Some(exp) = resp["peer_not_after"]
        .as_str()
        .or_else(|| resp["peer_cert"]["not_after_rfc3339"].as_str())
    {
        println!("  not_after   : {exp}");
    }
    if let Some(err) = resp["error"].as_str()
        && !err.is_empty()
    {
        println!("  error       : {err}");
    }
    if !ok {
        let primary_ok = resp["primary_transport_ok"].as_bool();
        let fallback_avail = resp["fallback_available"].as_bool();
        if fallback_avail == Some(true) && primary_ok != Some(false) {
            let fallback_transport = resp["fallback_transport"]
                .as_str()
                .or_else(|| resp["primary_transport"].as_str())
                .or_else(|| resp["transport"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("primary");
            println!(
                "  fallback    : allowed (mtls_required=off; primary transport healthy at {fallback_transport})"
            );
        } else if fallback_avail == Some(false) {
            println!(
                "  policy      : fail-shut (no fallback until mTLS is fixed or mtls_required is turned off)"
            );
        }
    }
    Ok(ok)
}

/// Calls a JSON-RPC method either on the local daemon (over Unix socket or TLS 1.3 mTLS
/// transparently via `ControlClient`) or forwarded through the local Lattice Hub
/// (`POST /api/rpc?machine=<peer>`, speaking TLS 1.3 mTLS when active) to a remote peer.
async fn call_daemon_or_remote_rpc(
    runtime_dir: &Path,
    remote_machine: Option<&str>,
    web_port: u16,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    call_daemon_or_remote_rpc_with_timeout(
        runtime_dir,
        remote_machine,
        web_port,
        method,
        params,
        std::time::Duration::from_secs(35),
    )
    .await
}

async fn call_daemon_or_remote_rpc_with_timeout(
    runtime_dir: &Path,
    remote_machine: Option<&str>,
    web_port: u16,
    method: &str,
    params: Value,
    read_timeout: std::time::Duration,
) -> Result<Value, Box<dyn std::error::Error>> {
    let Some(machine) = normalize_remote_machine(remote_machine) else {
        let mut client = connect_cli_or_seat(runtime_dir).await?;
        return Ok(client.call_with_timeout(method, params, read_timeout).await?);
    };

    if machine.len() > 128
        || !machine
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid --machine target '{machine}': only ASCII alphanumeric, '.', '_', '-' allowed"
        )
        .into());
    }

    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))?;
    let path = format!("/api/rpc?machine={machine}");
    let (status, parsed) = hub_http_request_json_with_tls_and_timeout(
        runtime_dir,
        web_port,
        "POST",
        &path,
        Some(&body),
        None,
        read_timeout,
    )
    .await?;
    if status >= 400 {
        let msg = parsed
            .get("error")
            .and_then(|e| {
                e.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| e.get("message").and_then(|m| m.as_str()).map(|s| s.to_string()))
            })
            .unwrap_or_else(|| parsed.to_string());
        return Err(format!("HTTP {status}: {msg}").into());
    }
    Ok(parsed)
}

fn parse_key_alg(raw: &str) -> Result<lattice_ipc::x509::KeyAlg, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "p256" | "ecdsa" | "ecdsa-p256" => Ok(lattice_ipc::x509::KeyAlg::P256),
        "ed25519" => Ok(lattice_ipc::x509::KeyAlg::Ed25519),
        other => Err(format!("invalid --alg '{other}': expected p256 | ed25519")),
    }
}

fn parse_tls_role(raw: &str) -> Result<(lattice_ipc::x509::CertRole, String), String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "daemon" => Ok((lattice_ipc::x509::CertRole::Peer, "daemon".to_string())),
        "hub" | "ui" => Ok((lattice_ipc::x509::CertRole::Peer, "ui".to_string())),
        "cli" | "client" => Ok((lattice_ipc::x509::CertRole::Client, "cli".to_string())),
        "peer" => Ok((lattice_ipc::x509::CertRole::Peer, "peer".to_string())),
        "server" => Ok((lattice_ipc::x509::CertRole::Server, "server".to_string())),
        other => Err(format!(
            "invalid TLS role '{other}': expected daemon | hub | cli | peer"
        )),
    }
}

fn parse_san_list(sans: &[String]) -> (Vec<String>, Vec<std::net::IpAddr>) {
    let mut dns = Vec::new();
    let mut ips = Vec::new();
    for s in sans {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
            ips.push(ip);
        } else {
            dns.push(trimmed.to_string());
        }
    }
    (dns, ips)
}

fn read_regular_file_bytes_no_symlink(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to read symlink: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > 256 * 1024 {
        return Err(format!(
            "file {} exceeds 256 KiB PEM limit",
            path.display()
        ));
    }
    fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
}

fn read_regular_file_no_symlink(path: &Path) -> Result<String, String> {
    let bytes = read_regular_file_bytes_no_symlink(path)?;
    String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to use symlink directory: {}", dir.display()));
    }
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("failed to stat directory {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to use symlink directory: {}", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to chmod 0700 {}: {e}", dir.display()))?;
    }
    Ok(())
}

fn validate_local_pki_dir(tls_dir: &Path) -> Result<(), String> {
    let ca_pem = read_regular_file_no_symlink(&tls_dir.join("ca.crt"))?;
    let daemon_crt = read_regular_file_no_symlink(&tls_dir.join("daemon.crt"))?;
    let daemon_key_bytes =
        ZeroizingBytes(read_regular_file_bytes_no_symlink(&tls_dir.join("daemon.key"))?);
    let daemon_key = ZeroizingString::new(
        std::str::from_utf8(daemon_key_bytes.as_slice())
            .map_err(|_| "daemon.key is not valid UTF-8 PEM".to_string())?
            .to_string(),
    );
    let res = lattice_ipc::x509::validate_mtls_bundle(
        &ca_pem,
        &daemon_crt,
        daemon_key.as_str(),
        lattice_ipc::x509::CertRole::Peer,
    );
    drop(daemon_key);
    drop(daemon_key_bytes);
    res.map_err(|e| format!("daemon mTLS PKI invalid in {}: {e}", tls_dir.display()))?;
    Ok(())
}

fn run_tls_init(
    tls_dir: &Path,
    alg: &str,
    days: u32,
    sans: &[String],
    force: bool,
) -> Result<Value, String> {
    let key_alg = parse_key_alg(alg)?;
    let ca_days = days.saturating_mul(10).max(3650);
    let machine_id = lattice_core::system_hostname()
        .unwrap_or_else(|| "local".to_string());
    let mut init_res =
        lattice_ipc::x509::init_pki_dir(tls_dir, &machine_id, ca_days, days, key_alg, force)?;

    if !sans.is_empty() {
        let (san_dns, san_ips) = parse_san_list(sans);
        let d_issued = lattice_ipc::x509::issue_to_dir(
            tls_dir,
            "daemon",
            lattice_ipc::x509::CertRole::Peer,
            &san_dns,
            &san_ips,
            days,
            key_alg,
            tls_dir,
        )?;
        let u_issued = lattice_ipc::x509::issue_to_dir(
            tls_dir,
            "ui",
            lattice_ipc::x509::CertRole::Peer,
            &san_dns,
            &san_ips,
            days,
            key_alg,
            tls_dir,
        )?;
        init_res.daemon_fingerprint_sha256 = d_issued.fingerprint_sha256;
        init_res.ui_fingerprint_sha256 = u_issued.fingerprint_sha256;
    }

    Ok(json!({
        "ok": true,
        "tls_dir": init_res.tls_dir.display().to_string(),
        "ca_fingerprint_sha256": init_res.ca_fingerprint_sha256,
        "daemon_fingerprint_sha256": init_res.daemon_fingerprint_sha256,
        "ui_fingerprint_sha256": init_res.ui_fingerprint_sha256,
        "cli_fingerprint_sha256": init_res.cli_fingerprint_sha256,
        "files": init_res.files,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_tls_issue(
    ca_dir: &Path,
    out_dir: &Path,
    role: &str,
    name: Option<&str>,
    sans: &[String],
    alg: &str,
    days: u32,
    force: bool,
) -> Result<Value, String> {
    let key_alg = parse_key_alg(alg)?;
    let (cert_role, default_stem) = parse_tls_role(role)?;
    let stem = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_stem);
    let cert_path = out_dir.join(format!("{stem}.crt"));
    let key_path = out_dir.join(format!("{stem}.key"));
    if !force && (cert_path.exists() || key_path.exists()) {
        return Err(format!(
            "certificate '{}' already exists in {} (pass --force to overwrite)",
            stem,
            out_dir.display()
        ));
    }
    let (san_dns, san_ips) = parse_san_list(sans);
    let issued = lattice_ipc::x509::issue_to_dir(
        ca_dir, stem, cert_role, &san_dns, &san_ips, days, key_alg, out_dir,
    )?;
    Ok(json!({
        "ok": true,
        "role": role,
        "stem": stem,
        "subject_cn": issued.subject_cn,
        "fingerprint_sha256": issued.fingerprint_sha256,
        "not_after_rfc3339": issued.not_after_rfc3339,
        "cert_path": cert_path.display().to_string(),
        "key_path": key_path.display().to_string(),
        "ca_path": out_dir.join("ca.crt").display().to_string(),
    }))
}

fn collect_local_tls_status(tls_dir: &Path, runtime_dir: &Path) -> Value {
    let inspect_one = |filename: &str| -> Value {
        let p = tls_dir.join(filename);
        if !p.exists() {
            return Value::Null;
        }
        match read_regular_file_no_symlink(&p)
            .and_then(|pem| lattice_ipc::x509::inspect_cert_pem(&pem))
        {
            Ok(meta) => serde_json::to_value(meta).unwrap_or(Value::Null),
            Err(e) => json!({ "error": e }),
        }
    };
    let discovery = lattice_ipc::tls::load_mtls_discovery(runtime_dir);
    json!({
        "tls_dir": tls_dir.display().to_string(),
        "certs": {
            "ca": inspect_one("ca.crt"),
            "daemon": inspect_one("daemon.crt"),
            "ui": inspect_one("ui.crt"),
            "cli": inspect_one("cli.crt"),
        },
        "discovery": discovery,
        "env": {
            "mtls_enabled": lattice_ipc::tls::mtls_env_enabled(),
            "mtls_required": lattice_ipc::tls::mtls_env_required(),
        }
    })
}

async fn run_doctor(runtime_dir: &Path, json_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    let detected = lattice_adapters::discover_installed_harnesses();
    let installed: Vec<&lattice_adapters::DetectedHarness> =
        detected.iter().filter(|h| h.installed).collect();

    let (daemon_info, tls_daemon_status, webhook_status) =
        match ControlClient::connect_and_auth_cli(runtime_dir, "cli").await {
            Ok(mut c) => {
                let info = c
                    .call("system.info", json!({}))
                    .await
                    .ok()
                    .and_then(|v| v.get("result").cloned());
                let tls = c
                    .call("tls.status", json!({}))
                    .await
                    .ok()
                    .and_then(|v| v.get("result").cloned());
                let wh = c
                    .call("webhook.status", json!({}))
                    .await
                    .ok()
                    .and_then(|v| v.get("result").cloned());
                (info, tls, wh)
            }
            Err(_) => (None, None, None),
        };
    let tls_dir = lattice_ipc::tls::default_tls_dir();
    let local_tls = collect_local_tls_status(&tls_dir, runtime_dir);
    let mtls_enabled = tls_daemon_status
        .as_ref()
        .and_then(|v| v["enabled"].as_bool())
        .or_else(|| local_tls["discovery"]["enabled"].as_bool())
        .unwrap_or_else(lattice_ipc::tls::mtls_env_enabled);
    let mtls_required = tls_daemon_status
        .as_ref()
        .and_then(|v| v["required"].as_bool())
        .or_else(|| local_tls["discovery"]["required"].as_bool())
        .unwrap_or_else(lattice_ipc::tls::mtls_env_required);
    let daemon_cert_days_left = local_tls["certs"]["daemon"]["days_until_expiry"].as_i64();
    let ca_cert_days_left = local_tls["certs"]["ca"]["days_until_expiry"].as_i64();
    let pki_present = local_tls["certs"]["ca"].is_object()
        && local_tls["certs"]["ca"].get("error").is_none();

    let bus_sock = runtime_dir.join("bus.sock");
    let bus_present = bus_sock.exists();
    let tc_key = lattice_tailcat::resolve_key_path("lattice", None);
    let tc_key_exists = tc_key.exists();
    let tc_ver = lattice_tailcat::version();

    let git_ver = Command::new("git")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    let clip_tools: Vec<&str> = if cfg!(windows) {
        ["clip.exe", "powershell.exe"]
            .into_iter()
            .filter(|b| lattice_adapters::find_harness_binary(b).is_some())
            .collect()
    } else {
        ["wl-paste", "xclip", "xsel", "pbpaste", "pngpaste"]
            .into_iter()
            .filter(|b| lattice_adapters::find_harness_binary(b).is_some())
            .collect()
    };

    let report = json!({
        "ok": true,
        "runtime_dir": runtime_dir.display().to_string(),
        "daemon": {
            "connected": daemon_info.is_some(),
            "pid": daemon_info.as_ref().and_then(|d| d["pid"].as_u64()),
            "storage_engine": daemon_info.as_ref().and_then(|d| d["storage_engine"].as_str()),
            "storage_schema_version": daemon_info.as_ref().and_then(|d| d["storage_schema_version"].as_u64()),
            "orchestrator_harness": daemon_info.as_ref().and_then(|d| d["orchestrator_harness"].as_str()),
            "transport": daemon_info.as_ref().map(|d| d["transport"].clone()).unwrap_or(Value::Null),
            "memory_tiers": daemon_info.as_ref().map(|d| d["memory_tiers"].clone()).unwrap_or(Value::Null),
            "hotwash": daemon_info.as_ref().map(|d| d["hotwash"].clone()).unwrap_or(Value::Null),
            "optional_modules": daemon_info.as_ref().map(|d| d["optional_modules"].clone()).unwrap_or(Value::Null),
        },
        "web_bus": {
            "socket": bus_sock.display().to_string(),
            "present": bus_present,
        },
        "mtls": {
            "enabled": mtls_enabled,
            "required": mtls_required,
            "pki_present": pki_present,
            "tls_dir": tls_dir.display().to_string(),
            "ca_days_remaining": ca_cert_days_left,
            "daemon_cert_days_remaining": daemon_cert_days_left,
            "daemon": tls_daemon_status,
        },
        "webhook": webhook_status,
        "tailcat": {
            "engine": tc_ver,
            "default_key_path": tc_key.display().to_string(),
            "has_identity": tc_key_exists,
        },
        "harnesses": {
            "installed_count": installed.len(),
            "installed": installed.iter().map(|h| json!({
                "provider": h.provider,
                "binary_path": h.binary_path,
                "supports_orchestrator": h.supports_orchestrator,
                "supports_json_metrics": h.supports_json_metrics,
                "supports_resume": h.supports_resume,
            })).collect::<Vec<_>>(),
        },
        "environment": {
            "ssh_session": tui_clipboard::is_ssh_session(),
            "term": std::env::var("TERM").ok(),
            "clipboard_tools": clip_tools,
            "osc5522_ready": tui_clipboard::supports_kitty_osc5522(),
            "git": git_ver,
        }
    });

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Lattice Doctor");
    println!("  runtime dir : {}", runtime_dir.display());
    if let Some(ref info) = daemon_info {
        let tr = &info["transport"];
        let mode = tr["mode"].as_str().unwrap_or("unknown");
        let port = tr["port"]
            .as_u64()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "none".to_string());
        let orch = info["orchestrator_harness"].as_str().unwrap_or("codex");
        let mem = info["optional_modules"]["semantic_memory"]
            .as_bool()
            .unwrap_or(false);
        let cron = info["optional_modules"]["cron_scheduler"]
            .as_bool()
            .unwrap_or(false);
        let engine = info["storage_engine"]
            .as_str()
            .unwrap_or("fjall-lsm");
        let schema_v = info["storage_schema_version"].as_u64().unwrap_or(0);
        let mt = &info["memory_tiers"];
        let hot_c = mt["hot"].as_u64().unwrap_or(0);
        let cold_c = mt["cold"].as_u64().unwrap_or(0);
        let hot_d = mt["hot_to_cold_days"].as_u64().unwrap_or(30);
        let cold_d = mt["cold_rolloff_days"].as_u64().unwrap_or(60);
        let hw = &info["hotwash"];
        let hw_active = hw["active"].as_bool().unwrap_or(false);
        let hw_harness = hw["harness"].as_str().unwrap_or("");
        let hw_model = hw["model"].as_str().unwrap_or("auto");
        let trc = &info["traces"];
        let trc_cnt = trc["span_count"].as_u64().unwrap_or(0);
        let trc_days = trc["retention_days"].as_u64().unwrap_or(7);
        let trc_in = trc["otlp_ingest_endpoint"]
            .as_str()
            .unwrap_or("disabled");
        let trc_fwd = trc["otlp_export"]["active"].as_bool().unwrap_or(false);
        let trc_fwd_ep = trc["otlp_export"]["endpoint"].as_str().unwrap_or("");
        println!(
            "  daemon      : ✓ running (pid={}) · transport={mode} (port={port}, port22=blocked)",
            info["pid"].as_u64().unwrap_or(0)
        );
        println!("  storage     : {engine} (schema v{schema_v}, bundled Fjall LSM — zero external DB binary)");
        println!("  orchestrator: {orch}");
        println!(
            "  memory      : semantic_memory={mem} · hot={hot_c} · cold={cold_c} (demote={hot_d}d, rolloff=+{cold_d}d)"
        );
        println!(
            "  traces      : spans={trc_cnt} · rolloff<={trc_days}d · otlp_ingest={trc_in} · forward={}",
            if trc_fwd { trc_fwd_ep } else { "off" }
        );
        if hw_active {
            println!("  hotwash     : ✓ active (harness={hw_harness}, model={hw_model}) · cron={cron}");
        } else {
            println!(
                "  hotwash     : · disabled (set --hotwash-enabled true --hotwash-harness <harness|auto>) · cron={cron}"
            );
        }
    } else {
        println!("  daemon      : · not running (bare `lattice` auto-starts in --tui-only mode)");
    }
    println!(
        "  web bus     : {} ({})",
        if bus_present { "✓ active" } else { "· inactive" },
        bus_sock.display()
    );
    let cert_days_str = match daemon_cert_days_left {
        Some(d) => format!(" · daemon_cert_expiry={d}d"),
        None if pki_present => " · ca=present".to_string(),
        None => " · pki=not initialized".to_string(),
    };
    println!(
        "  mtls        : enabled={mtls_enabled} · required={mtls_required}{cert_days_str} ({})",
        tls_dir.display()
    );
    if let Some(ref wh) = webhook_status {
        let wh_en = wh["enabled"].as_bool().unwrap_or(false);
        let wh_bind = wh["bind_addr"].as_str().unwrap_or("");
        let wh_rx = wh["total_received"].as_u64().unwrap_or(0);
        let wh_ok = wh["total_accepted"].as_u64().unwrap_or(0);
        let wh_rej = wh["total_rejected"].as_u64().unwrap_or(0);
        if wh_en {
            println!(
                "  webhook     : ✓ listening ({wh_bind}) · received={wh_rx} accepted={wh_ok} rejected={wh_rej}"
            );
        } else {
            println!("  webhook     : · disabled");
        }
    }
    println!(
        "  tailcat     : ✓ {tc_ver} · identity={} ({})",
        if tc_key_exists { "present" } else { "not yet created" },
        tc_key.display()
    );
    let names: Vec<&str> = installed.iter().map(|h| h.provider.as_str()).collect();
    println!(
        "  harnesses   : {} installed ({})",
        installed.len(),
        names.join(", ")
    );
    for h in &installed {
        println!(
            "                ✓ {:<14} {}",
            h.provider,
            h.binary_path.as_deref().unwrap_or("builtin")
        );
    }
    println!(
        "  clipboard   : ssh={} · osc5522={} · local_tools=[{}]",
        tui_clipboard::is_ssh_session(),
        tui_clipboard::supports_kitty_osc5522(),
        clip_tools.join(", ")
    );
    println!(
        "  git         : {}",
        git_ver.as_deref().unwrap_or("not found")
    );
    Ok(())
}

/// Build the full clap `Command` tree for shell tab autocomplete, grafting the bundled
/// `lattice daemon` subcommands (`start`, `stop`, `status`, `version` + flags) into `daemon`.
fn build_completion_command() -> clap::Command {
    let daemon_cmd = lattice_daemon::cli::build_command().name("daemon");
    let mut root = Cli::command();
    root = root.mut_subcommand("daemon", |_| daemon_cmd.clone());
    root
}

fn detect_user_shell() -> Option<Shell> {
    let shell_env = std::env::var("SHELL").ok()?;
    let base = Path::new(&shell_env)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match base.as_str() {
        "bash" => Some(Shell::Bash),
        "zsh" => Some(Shell::Zsh),
        "fish" => Some(Shell::Fish),
        "elvish" => Some(Shell::Elvish),
        "pwsh" | "powershell" => Some(Shell::PowerShell),
        _ => None,
    }
}

fn generate_completions_string(shell: Shell) -> String {
    let mut cmd = build_completion_command();
    let mut buf = Vec::new();
    generate(shell, &mut cmd, "lattice", &mut buf);
    String::from_utf8(buf).unwrap_or_default()
}

fn run_completions(
    shell: Option<Shell>,
    install: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let target_shell = match shell {
        Some(s) => s,
        None if install => detect_user_shell().ok_or(
            "could not detect shell from $SHELL; pass one explicitly: bash | zsh | fish | powershell | elvish",
        )?,
        None => {
            return Err(
                "specify a shell (bash | zsh | fish | powershell | elvish) or pass --install to auto-detect $SHELL"
                    .into(),
            );
        }
    };

    let script = generate_completions_string(target_shell);
    if !install {
        print!("{script}");
        return Ok(());
    }

    let home = lattice_core::platform::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let xdg_data = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".local/share"));
    let xdg_config = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home.join(".config"));

    let (dest, hint) = match target_shell {
        Shell::Bash => (
            xdg_data.join("bash-completion/completions/lattice"),
            "Open a new shell or run: source ~/.local/share/bash-completion/completions/lattice",
        ),
        Shell::Zsh => (
            home.join(".zfunc/_lattice"),
            "Ensure `fpath=(~/.zfunc $fpath); autoload -Uz compinit && compinit` is in ~/.zshrc",
        ),
        Shell::Fish => (
            xdg_config.join("fish/completions/lattice.fish"),
            "Fish automatically loads completions on next prompt (or `source ~/.config/fish/completions/lattice.fish`)",
        ),
        Shell::Elvish => (
            xdg_config.join("elvish/lib/lattice.elv"),
            "Add `use lattice` to ~/.config/elvish/rc.elv",
        ),
        Shell::PowerShell => (
            xdg_config.join("powershell/lattice.ps1"),
            "Dot-source this file from your PowerShell $PROFILE",
        ),
        _ => {
            return Err(format!("unsupported shell for --install: {target_shell:?}").into());
        }
    };

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&dest, &script)?;
    println!("Installed {target_shell} tab completions -> {}", dest.display());
    println!("{hint}");
    Ok(())
}

#[cfg(test)]
mod cli_completions_tests {
    use super::*;

    #[test]
    fn completions_cover_top_level_tailcat_setkey_and_daemon_flags() {
        // Large clap derive tree uses >2 MiB stack in unoptimized debug builds; run on an 8 MiB thread.
        let handle = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
                    let out = generate_completions_string(shell);
                    assert!(!out.is_empty(), "empty completion script for {shell:?}");
                    assert!(out.contains("tailcat"), "{shell:?} missing tailcat");
                    assert!(out.contains("setkey"), "{shell:?} missing tailcat setkey");
                    assert!(out.contains("completions"), "{shell:?} missing completions");
                    assert!(out.contains("tailcat-seed"), "{shell:?} missing daemon tailcat-seed");
                    assert!(out.contains("tui-only"), "{shell:?} missing tui-only");
                    assert!(out.contains("webhook"), "{shell:?} missing webhook");
                    assert!(out.contains("flow"), "{shell:?} missing flow");
                    assert!(out.contains("tls"), "{shell:?} missing tls");
                }
            })
            .expect("spawn completion test thread");
        handle.join().expect("completion test passed");
    }

    #[test]
    fn clap_parses_automation_tls_and_no_alias_collisions() {
        let handle = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                // Verify clap debug_assert passes (catches any alias or arg name collisions!)
                Cli::command().debug_assert();

                // 1. lattice loop create / upsert / list / run / logs / pause / resume / delete / status
                let c = Cli::try_parse_from([
                    "lattice",
                    "loop",
                    "create",
                    "triage-loop",
                    "--kind",
                    "queue_consumer",
                    "--queue",
                    "tickets",
                    "--source-machine",
                    "peer1",
                    "--concurrency",
                    "4",
                    "--rate-limit-per-min",
                    "60",
                    "--lease-ms",
                    "45000",
                    "--action-kind",
                    "agent",
                    "--action-seat",
                    "seat-a",
                    "--action-harness",
                    "codex",
                    "--action-model",
                    "o3",
                    "--action-prompt",
                    "Fix {{id}}",
                    "--output-queue",
                    "done",
                    "--machine",
                    "peer2",
                    "--json",
                ])
                .expect("parse loop create");
                assert_eq!(c.machine.as_deref(), Some("peer2"));
                assert!(c.json);
                assert!(matches!(
                    c.command,
                    Some(Commands::Loop {
                        action: LoopAction::Create { .. }
                    })
                ));

                Cli::try_parse_from(["lattice", "loop", "list", "--all-machines", "--enabled-only"])
                    .expect("parse loop list");
                Cli::try_parse_from(["lattice", "loop", "run", "triage-loop", "--dry-run"])
                    .expect("parse loop run");
                Cli::try_parse_from(["lattice", "loop", "logs", "triage-loop", "--limit", "20"])
                    .expect("parse loop logs");
                Cli::try_parse_from(["lattice", "loop", "status"]).expect("parse loop status");

                // 2. lattice watch still parses cleanly without alias collision
                let cw = Cli::try_parse_from(["lattice", "watch", "status"]).expect("parse watch");
                assert!(matches!(cw.command, Some(Commands::Watch { .. })));

                // 3. lattice webhook create / test / list / status
                let cwh = Cli::try_parse_from([
                    "lattice",
                    "webhook",
                    "create",
                    "gh-issues",
                    "--target-queue",
                    "peer1:issues",
                    "--auth-mode",
                    "hmac_sha256",
                    "--secret-ref",
                    "gh_secret",
                    "--hmac-format",
                    "github",
                    "--signature-header",
                    "X-Hub-Signature-256",
                    "--replay-header",
                    "X-GitHub-Delivery",
                    "--max-skew-secs",
                    "300",
                    "--extract-path",
                    "issue",
                    "--expose-via-hub",
                ])
                .expect("parse webhook create");
                assert!(matches!(
                    cwh.command,
                    Some(Commands::Webhook {
                        action: WebhookAction::Create { .. }
                    })
                ));

                Cli::try_parse_from([
                    "lattice",
                    "webhook",
                    "test",
                    "gh-issues",
                    "--payload",
                    "{\"ok\":true}",
                    "--header",
                    "X-GitHub-Event:issues",
                    "--dry-run",
                ])
                .expect("parse webhook test");

                // 4. lattice flow apply / list / get / delete
                let cf = Cli::try_parse_from([
                    "lattice",
                    "flow",
                    "apply",
                    "-",
                    "--dry-run",
                    "--machine",
                    "peer1",
                ])
                .expect("parse flow apply");
                assert!(matches!(
                    cf.command,
                    Some(Commands::Flow {
                        action: FlowAction::Apply { dry_run: true, .. }
                    })
                ));
                Cli::try_parse_from(["lattice", "flow", "delete", "my-flow", "--cascade"])
                    .expect("parse flow delete");

                // 5. lattice msg send / inbox / ack / reply / list + lattice tell (no alias collision!)
                let cm = Cli::try_parse_from([
                    "lattice",
                    "msg",
                    "send",
                    "seat-beta",
                    "please run tests",
                    "--to-machine",
                    "peer1",
                    "--from",
                    "seat-alpha",
                    "--correlation-id",
                    "corr-1",
                    "--reply-to",
                    "seat-alpha",
                    "--priority",
                    "10",
                    "--ttl-ms",
                    "60000",
                    "--no-wait-idle",
                ])
                .expect("parse msg send");
                assert!(matches!(
                    cm.command,
                    Some(Commands::Msg {
                        action: MsgAction::Send {
                            no_wait_idle: true,
                            ..
                        }
                    })
                ));
                Cli::try_parse_from(["lattice", "msg", "inbox", "--seat", "seat-beta"])
                    .expect("parse msg inbox");
                Cli::try_parse_from([
                    "lattice",
                    "msg",
                    "ack",
                    "am_123",
                    "--result",
                    "{\"ok\":true}",
                ])
                .expect("parse msg ack");
                Cli::try_parse_from(["lattice", "msg", "reply", "am_123", "all green"])
                    .expect("parse msg reply");
                Cli::try_parse_from(["lattice", "msg", "list", "--all-machines"])
                    .expect("parse msg list");
                let ct = Cli::try_parse_from(["lattice", "tell", "codex", "hi"])
                    .expect("parse tell");
                assert!(matches!(ct.command, Some(Commands::Tell { .. })));

                // 6. lattice tls init / issue / import / enable / disable / rotate / status
                Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "init",
                    "--alg",
                    "ed25519",
                    "--days",
                    "90",
                    "--san",
                    "myhost.local",
                    "--san",
                    "10.0.0.5",
                    "--force",
                ])
                .expect("parse tls init");
                Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "issue",
                    "peer",
                    "--name",
                    "worker-1",
                    "--san",
                    "worker-1.local",
                ])
                .expect("parse tls issue positional");
                Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "issue",
                    "--role",
                    "cli",
                    "--name",
                    "ops-cli",
                ])
                .expect("parse tls issue --role");

                // 7. lattice policy list / status / show / set / reset
                let cp_list = Cli::try_parse_from([
                    "lattice",
                    "policy",
                    "list",
                    "--machine",
                    "peer-a",
                    "--json",
                ])
                .expect("parse policy list");
                assert_eq!(cp_list.machine.as_deref(), Some("peer-a"));
                assert!(cp_list.json);
                assert!(matches!(
                    cp_list.command,
                    Some(Commands::Policy {
                        action: PolicyAction::List { all_machines: false }
                    })
                ));

                let cp_status = Cli::try_parse_from(["lattice", "policy", "status", "--all-machines"])
                    .expect("parse policy status");
                assert!(matches!(
                    cp_status.command,
                    Some(Commands::Policy {
                        action: PolicyAction::List { all_machines: true }
                    })
                ));

                Cli::try_parse_from(["lattice", "policy", "show"]).expect("parse policy show");

                let cp_set = Cli::try_parse_from(["lattice", "policy", "set", "files_write", "off"])
                    .expect("parse policy set");
                assert!(matches!(
                    cp_set.command,
                    Some(Commands::Policy {
                        action: PolicyAction::Set { ref feature, ref value }
                    }) if feature == "files_write" && value == "off"
                ));

                let cp_set_all = Cli::try_parse_from(["lattice", "policy", "set", "all", "on"])
                    .expect("parse policy set all");
                assert!(matches!(
                    cp_set_all.command,
                    Some(Commands::Policy {
                        action: PolicyAction::Set { ref feature, ref value }
                    }) if feature == "all" && value == "on"
                ));

                let cp_reset = Cli::try_parse_from(["lattice", "policy", "reset", "--json"])
                    .expect("parse policy reset");
                assert!(cp_reset.json);
                assert!(matches!(
                    cp_reset.command,
                    Some(Commands::Policy {
                        action: PolicyAction::Reset
                    })
                ));

                assert_eq!(parse_policy_bool("on").unwrap(), true);
                assert_eq!(parse_policy_bool("true").unwrap(), true);
                assert_eq!(parse_policy_bool("1").unwrap(), true);
                assert_eq!(parse_policy_bool("off").unwrap(), false);
                assert_eq!(parse_policy_bool("false").unwrap(), false);
                assert_eq!(parse_policy_bool("0").unwrap(), false);
                assert!(parse_policy_bool("maybe").is_err());

                Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "import",
                    "--ca",
                    "ca.crt",
                    "--cert",
                    "daemon.crt",
                    "--key",
                    "daemon.key",
                    "--role",
                    "daemon",
                    "--to-vault",
                ])
                .expect("parse tls import");
                Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "enable",
                    "--required",
                    "--strict-web",
                ])
                .expect("parse tls enable");
                Cli::try_parse_from(["lattice", "tls", "disable"]).expect("parse tls disable");
                Cli::try_parse_from(["lattice", "tls", "rotate", "--role", "all", "--reload"])
                    .expect("parse tls rotate --reload");
                Cli::try_parse_from(["lattice", "tls", "rotate", "--role", "daemon", "--no-reload"])
                    .expect("parse tls rotate --no-reload");
                Cli::try_parse_from(["lattice", "tls", "status"]).expect("parse tls status");

                // 7. Upgraded queue create / push / work & adapter create / call / cursor
                Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "create",
                    "jobs",
                    "--max-depth",
                    "1000",
                    "--ttl-ms",
                    "60000",
                    "--completed-retention-ms",
                    "86400000",
                    "--idempotency-ttl-ms",
                    "3600000",
                    "--dlq",
                    "jobs-dlq",
                    "--dlq-alert",
                    "seat-ops",
                    "--namespace",
                    "host",
                    "--control-only",
                ])
                .expect("parse queue create upgraded");
                Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "push",
                    "jobs",
                    "--ttl-ms",
                    "30000",
                    "--target-machine",
                    "peer1",
                ])
                .expect("parse queue push upgraded");
                let cqw = Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "work",
                    "jobs",
                    "--to-agent",
                    "seat-worker",
                    "--prompt-template",
                    "Process {{id}}",
                    "--from-machine",
                    "peer1",
                    "--concurrency",
                    "4",
                    "--once",
                ])
                .expect("parse queue work --to-agent");
                assert!(matches!(
                    cqw.command,
                    Some(Commands::Queue {
                        action: QueueAction::Work {
                            exec_cmd: None,
                            to_agent: Some(_),
                            concurrency: 4,
                            ..
                        }
                    })
                ));
                // Multi-lane queue & loop CLI flags
                Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "push",
                    "jobs",
                    "--lane",
                    "urgent",
                    "--payload",
                    "{\"k\":1}",
                ])
                .expect("parse queue push --lane");
                Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "pull",
                    "jobs",
                    "--lane",
                    "urgent",
                    "--lane",
                    "default,batch",
                    "--strategy",
                    "round_robin",
                    "--limit",
                    "3",
                ])
                .expect("parse queue pull --lane --strategy");
                Cli::try_parse_from(["lattice", "queue", "pause", "jobs", "--lane", "batch"])
                    .expect("parse queue pause --lane");
                Cli::try_parse_from(["lattice", "queue", "resume", "jobs", "--lane", "batch"])
                    .expect("parse queue resume --lane");
                let cqw_multi = Cli::try_parse_from([
                    "lattice",
                    "queue",
                    "work",
                    "--queue",
                    "jobs",
                    "--queue",
                    "emails,alerts",
                    "--lane",
                    "urgent",
                    "--lane",
                    "default",
                    "--strategy",
                    "strict",
                    "--to-queue",
                    "done-q",
                    "--once",
                ])
                .expect("parse queue work multi-queue & multi-lane");
                assert!(matches!(
                    cqw_multi.command,
                    Some(Commands::Queue {
                        action: QueueAction::Work {
                            ref extra_queues,
                            ref lanes,
                            ref strategy,
                            ..
                        }
                    }) if extra_queues.len() == 3 && lanes.len() == 2 && strategy == "strict"
                ));
                let cl_lanes = Cli::try_parse_from([
                    "lattice",
                    "loop",
                    "create",
                    "rr-consumer",
                    "--kind",
                    "queue_consumer",
                    "--queue",
                    "jobs",
                    "--lane",
                    "urgent",
                    "--lane",
                    "batch",
                    "--lane-strategy",
                    "round_robin",
                    "--action-kind",
                    "enqueue",
                    "--action-queue",
                    "out-q",
                ])
                .expect("parse loop create --lane --lane-strategy");
                assert!(matches!(
                    cl_lanes.command,
                    Some(Commands::Loop {
                        action: LoopAction::Create {
                            ref lanes,
                            lane_strategy: Some(ref strat),
                            ..
                        }
                    }) if lanes.len() == 2 && strat == "round_robin"
                ));
                let cac = Cli::try_parse_from([
                    "lattice",
                    "adapter",
                    "create",
                    "proto-svc",
                    "--url",
                    "https://api.example.com/v1/items",
                    "--protocol",
                    "protobuf",
                    "--proto-field",
                    "1=id",
                    "--proto-field",
                    "2=title",
                    "--route-match-mode",
                    "all",
                    "--allow-adapter-invoke",
                    "--target-machine",
                    "peer1",
                ])
                .expect("parse adapter create --proto-field");
                assert!(matches!(
                    cac.command,
                    Some(Commands::Adapter {
                        action: ApiAdapterAction::Create {
                            allow_adapter_invoke: Some(true),
                            ..
                        }
                    })
                ));
                Cli::try_parse_from([
                    "lattice",
                    "adapter",
                    "call",
                    "proto-svc",
                    "--use-cursor",
                    "--cursor-scope",
                    "tenant-a",
                ])
                .expect("parse adapter call --use-cursor");
                Cli::try_parse_from([
                    "lattice",
                    "adapter",
                    "cursor",
                    "get",
                    "proto-svc",
                    "--scope",
                    "tenant-a",
                ])
                .expect("parse adapter cursor get");
                Cli::try_parse_from(["lattice", "adapter", "cursor", "reset", "proto-svc"])
                    .expect("parse adapter cursor reset");

                // Verify zero clap flag/alias collisions across the entire CLI
                Cli::command().debug_assert();

                // Machines mTLS add / mtls / test-mtls + tls test parsing
                let fp64 = "a".repeat(64);
                let cm_add = Cli::try_parse_from([
                    "lattice",
                    "machines",
                    "add",
                    "gpu-box",
                    "--tailcat",
                    "tc-demo-addr",
                    "--mtls",
                    "--mtls-port",
                    "3479",
                    "--mtls-ca",
                    "/tmp/ca.crt",
                    "--mtls-cert",
                    "/tmp/cli.crt",
                    "--mtls-key",
                    "/tmp/cli.key",
                    "--mtls-server-name",
                    "gpu-box.local",
                    "--mtls-fingerprint",
                    &fp64,
                ])
                .expect("parse machines add --mtls");
                assert!(matches!(
                    cm_add.command,
                    Some(Commands::Machines {
                        action: MachinesAction::Add {
                            mtls: true,
                            mtls_port: Some(3479),
                            mtls_ca: Some(_),
                            mtls_cert: Some(_),
                            mtls_key: Some(_),
                            mtls_server_name: Some(_),
                            mtls_fingerprint: Some(_),
                            ..
                        }
                    })
                ));

                let cm_mtls = Cli::try_parse_from([
                    "lattice",
                    "machines",
                    "mtls",
                    "local",
                    "--enable",
                    "--port",
                    "3479",
                    "--server-name",
                    "localhost",
                    "--fingerprint",
                    &fp64,
                ])
                .expect("parse machines mtls local --enable");
                assert!(matches!(
                    cm_mtls.command,
                    Some(Commands::Machines {
                        action: MachinesAction::Mtls {
                            ref id,
                            enable: true,
                            disable: false,
                            port: Some(3479),
                            ..
                        }
                    }) if id == "local"
                ));

                let cm_mtls_clear = Cli::try_parse_from([
                    "lattice",
                    "machines",
                    "mtls",
                    "tc3",
                    "--disable",
                    "--clear-certs",
                ])
                .expect("parse machines mtls tc3 --disable --clear-certs");
                assert!(matches!(
                    cm_mtls_clear.command,
                    Some(Commands::Machines {
                        action: MachinesAction::Mtls {
                            ref id,
                            enable: false,
                            disable: true,
                            clear_certs: true,
                            ..
                        }
                    }) if id == "tc3"
                ));

                assert!(
                    Cli::try_parse_from([
                        "lattice",
                        "machines",
                        "mtls",
                        "local",
                        "--enable",
                        "--disable",
                    ])
                    .is_err(),
                    "--enable and --disable must conflict"
                );

                let cm_test = Cli::try_parse_from([
                    "lattice",
                    "machines",
                    "test-mtls",
                    "local",
                    "--port",
                    "3479",
                    "--server-name",
                    "localhost",
                ])
                .expect("parse machines test-mtls local");
                assert!(matches!(
                    cm_test.command,
                    Some(Commands::Machines {
                        action: MachinesAction::TestMtls {
                            ref id,
                            port: Some(3479),
                            ..
                        }
                    }) if id == "local"
                ));

                let ct_direct = Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "test",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    "3479",
                    "--pqc-required",
                ])
                .expect("parse tls test direct");
                assert!(ct_direct.machine.is_none());
                assert!(matches!(
                    ct_direct.command,
                    Some(Commands::Tls {
                        action: TlsAction::Test {
                            host: Some(ref h),
                            port: Some(3479),
                            pqc_required: true,
                            ..
                        }
                    }) if h == "127.0.0.1"
                ));

                let ct_machine = Cli::try_parse_from([
                    "lattice",
                    "tls",
                    "test",
                    "--machine",
                    "local",
                    "--port",
                    "3479",
                ])
                .expect("parse tls test --machine local");
                assert_eq!(ct_machine.machine.as_deref(), Some("local"));
                assert!(matches!(
                    ct_machine.command,
                    Some(Commands::Tls {
                        action: TlsAction::Test {
                            port: Some(3479),
                            ..
                        }
                    })
                ));
            })
            .expect("spawn clap test thread");
        handle.join().expect("clap parse tests passed");
    }

    #[test]
    fn mtls_pem_bundle_validation_all_or_none_symlink_and_size_cap() {
        let unique = format!(
            "lattice-mtls-bundle-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        fs::create_dir_all(&root).unwrap();

        let ca_p = root.join("ca.crt");
        let cert_p = root.join("cli.crt");
        let key_p = root.join("cli.key");
        fs::write(&ca_p, "CA-PEM").unwrap();
        fs::write(&cert_p, "CERT-PEM").unwrap();
        fs::write(&key_p, "KEY-PEM").unwrap();

        // All-or-none enforcement
        assert!(load_optional_mtls_cert_bundle(None, None, None, "mtls-").unwrap().is_none());
        let partial_err =
            load_optional_mtls_cert_bundle(Some(&ca_p), None, None, "mtls-").err().unwrap();
        assert!(partial_err.contains("--mtls-ca"));
        assert!(load_optional_mtls_cert_bundle(Some(&ca_p), Some(&cert_p), None, "").is_err());

        // Symlink rejection
        #[cfg(unix)]
        {
            let key_link = root.join("key-link.pem");
            std::os::unix::fs::symlink(&key_p, &key_link).unwrap();
            let sym_err = load_optional_mtls_cert_bundle(Some(&ca_p), Some(&cert_p), Some(&key_link), "")
                .err()
                .unwrap();
            assert!(sym_err.contains("symlink"), "got: {sym_err}");
        }

        // 128 KiB size limit rejection
        let huge_p = root.join("huge.pem");
        fs::write(&huge_p, vec![b'A'; (MAX_MTLS_UPLOAD_PEM_BYTES as usize) + 1]).unwrap();
        let size_err = load_optional_mtls_cert_bundle(Some(&huge_p), Some(&cert_p), Some(&key_p), "")
            .err()
            .unwrap();
        assert!(size_err.contains("128 KiB"), "got: {size_err}");

        // Valid bundle succeeds
        let bundle = load_optional_mtls_cert_bundle(Some(&ca_p), Some(&cert_p), Some(&key_p), "")
            .unwrap()
            .unwrap();
        assert_eq!(bundle.ca_pem, "CA-PEM");
        assert_eq!(bundle.cert_pem, "CERT-PEM");
        assert_eq!(bundle.key_pem.as_str(), "KEY-PEM");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn direct_tls_test_roundtrip_pass_wrong_ca_and_wrong_fingerprint() {
        use std::net::{Ipv4Addr, SocketAddr};
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let unique = format!(
            "lattice-tls-direct-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let pki_a = root.join("pki-a");
        let pki_b = root.join("pki-b");

        let init_a = run_tls_init(&pki_a, "p256", 30, &[], true).expect("init pki_a");
        let _init_b = run_tls_init(&pki_b, "p256", 30, &[], true).expect("init pki_b");
        let expected_daemon_fp = init_a["daemon_fingerprint_sha256"]
            .as_str()
            .expect("daemon fp")
            .to_string();

        let (ca_a, srv_cert_a, srv_key_a) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&pki_a), "daemon").expect("server pem");
        let srv_cfg = lattice_ipc::tls::build_mtls_server_config(&ca_a, &srv_cert_a, &srv_key_a)
            .expect("server tls cfg");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let acceptor = TlsAcceptor::from(srv_cfg);

            // Spawn server accepting 3 sequential connections (pass, wrong CA, wrong fingerprint)
            let srv = tokio::spawn(async move {
                for _ in 0..3 {
                    if let Ok((tcp, _)) = listener.accept().await
                        && let Ok(mut tls) = acceptor.accept(tcp).await
                    {
                        let _ = tls.shutdown().await;
                    }
                }
            });

            // 1. PASS with valid PKI + matching fingerprint + pqc_required=true
            let pass_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port,
                fallback_port: None,
                ca: Some(pki_a.join("ca.crt")),
                cert: Some(pki_a.join("cli.crt")),
                key: Some(pki_a.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: Some(expected_daemon_fp.clone()),
                pqc_required: true,
            })
            .await
            .expect("direct test call ok");
            let pass_json = serde_json::to_string(&pass_res).unwrap();
            assert!(!pass_json.contains("PRIVATE KEY"), "never leak key");
            assert_eq!(pass_res["ok"], json!(true), "expected PASS: {pass_res}");
            assert_eq!(pass_res["protocol"], json!("TLSv1.3"));
            assert_eq!(pass_res["key_exchange"], json!("X25519MLKEM768"));
            assert_eq!(pass_res["pqc"], json!(true));
            assert_eq!(pass_res["peer_fingerprint_sha256"], json!(expected_daemon_fp));
            assert_eq!(pass_res["fingerprint_matched"], json!(true));

            // 2. FAIL with wrong CA (pki_b trusts CA B, server presents CA A)
            let wrong_ca_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port,
                fallback_port: None,
                ca: Some(pki_b.join("ca.crt")),
                cert: Some(pki_b.join("cli.crt")),
                key: Some(pki_b.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: None,
                pqc_required: false,
            })
            .await
            .expect("wrong CA test returns structured failure");
            assert_eq!(wrong_ca_res["ok"], json!(false), "wrong CA must fail");
            assert!(
                wrong_ca_res["error"]
                    .as_str()
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            );

            // 3. FAIL with wrong pinned fingerprint
            let wrong_fp = "0".repeat(64);
            let wrong_fp_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port,
                fallback_port: None,
                ca: None,
                cert: None,
                key: None,
                dir: Some(pki_a.clone()),
                server_name: None,
                fingerprint: Some(wrong_fp),
                pqc_required: false,
            })
            .await
            .expect("wrong fingerprint returns structured failure");
            assert_eq!(wrong_fp_res["ok"], json!(false), "wrong fingerprint must fail");
            assert_eq!(wrong_fp_res["fingerprint_matched"], json!(false));
            assert!(
                wrong_fp_res["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("fingerprint mismatch")
            );

            let _ = srv.await;
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_machine_mtls_endpoints_send_expected_methods_and_payloads() {
        use std::net::{Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let unique = format!(
            "lattice-hub-mtls-http-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let rt_dir = root.join("rt");
        fs::create_dir_all(&rt_dir).unwrap();
        let ca_p = root.join("ca.crt");
        let cert_p = root.join("cli.crt");
        let key_p = root.join("cli.key");
        fs::write(&ca_p, "TEST-CA-PEM").unwrap();
        fs::write(&cert_p, "TEST-CERT-PEM").unwrap();
        fs::write(&key_p, "TEST-PRIVATE-KEY-PEM").unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind mock hub");
            let port = listener.local_addr().expect("addr").port();

            let srv = tokio::spawn(async move {
                let mut seen = Vec::new();
                for _ in 0..3 {
                    let (mut sock, _) = listener.accept().await.expect("accept");
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut tmp).await.expect("read");
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                            let content_len: usize = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= pos + 4 + content_len {
                                let req_line = head.lines().next().unwrap_or("").to_string();
                                let body_val: Value =
                                    serde_json::from_slice(&buf[pos + 4..pos + 4 + content_len])
                                        .unwrap_or(Value::Null);
                                seen.push((req_line.clone(), body_val));
                                let resp_body = if req_line.starts_with("POST /api/machines ") {
                                    json!({"id":"tc9","label":"gpu","mode":"tailcat","mtls":true,"mtls_port":3479})
                                } else if req_line.starts_with("PATCH /api/machines/tc9 ") {
                                    json!({"id":"tc9","mtls":false,"mtls_has_custom_certs":false})
                                } else {
                                    json!({"ok":true,"target":"127.0.0.1:3479","protocol":"TLSv1.3","cipher":"TLS_AES_256_GCM_SHA384","key_exchange":"X25519MLKEM768","pqc":true,"latency_ms":3})
                                };
                                let s = serde_json::to_string(&resp_body).unwrap();
                                let http = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    s.len(),
                                    s
                                );
                                sock.write_all(http.as_bytes()).await.expect("write");
                                break;
                            }
                        }
                    }
                }
                seen
            });

            let fp = "b".repeat(64);
            let add_resp = run_hub_machine_add_mtls(
                &rt_dir,
                port,
                "gpu",
                None,
                Some("tc-gpu-addr"),
                3478,
                true,
                Some(3479),
                Some(&ca_p),
                Some(&cert_p),
                Some(&key_p),
                Some("gpu.local"),
                Some(&fp),
                Some("private"),
                Some("aws-derp"),
            )
            .await
            .expect("POST /api/machines");
            assert_eq!(add_resp["id"], json!("tc9"));

            let patch_resp = run_hub_machine_mtls_patch(
                &rt_dir,
                port,
                "tc9",
                false,
                true,
                None,
                None,
                None,
                None,
                None,
                None,
                true,
            )
            .await
            .expect("PATCH /api/machines/tc9");
            assert_eq!(patch_resp["mtls"], json!(false));

            let test_resp = run_hub_machine_test_mtls(
                &rt_dir,
                port,
                "local",
                Some(3479),
                Some(&ca_p),
                Some(&cert_p),
                Some(&key_p),
                Some("localhost"),
                Some(&fp),
            )
            .await
            .expect("POST /api/machines/local/test-mtls");
            assert_eq!(test_resp["ok"], json!(true));

            let seen = srv.await.expect("mock hub join");
            assert_eq!(seen.len(), 3);
            assert!(seen[0].0.starts_with("POST /api/machines "));
            assert_eq!(seen[0].1["mtls"], json!(true));
            assert_eq!(seen[0].1["mtls_port"], json!(3479));
            assert_eq!(seen[0].1["mtls_server_name"], json!("gpu.local"));
            assert_eq!(seen[0].1["mtls_fingerprint"], json!(fp));
            assert_eq!(seen[0].1["mtls_certs"]["ca_pem"], json!("TEST-CA-PEM"));
            assert_eq!(seen[0].1["mtls_certs"]["cert_pem"], json!("TEST-CERT-PEM"));
            assert_eq!(seen[0].1["mtls_certs"]["key_pem"], json!("TEST-PRIVATE-KEY-PEM"));

            assert!(seen[1].0.starts_with("PATCH /api/machines/tc9 "));
            assert_eq!(seen[1].1["mtls"], json!(false));
            assert_eq!(seen[1].1["mtls_clear_certs"], json!(true));

            assert!(seen[2].0.starts_with("POST /api/machines/local/test-mtls "));
            assert_eq!(seen[2].1["port"], json!(3479));
            assert_eq!(seen[2].1["server_name"], json!("localhost"));
            assert_eq!(seen[2].1["fingerprint"], json!(fp));
            assert_eq!(seen[2].1["ca_pem"], json!("TEST-CA-PEM"));
            assert_eq!(seen[2].1["cert_pem"], json!("TEST-CERT-PEM"));
            assert_eq!(seen[2].1["key_pem"], json!("TEST-PRIVATE-KEY-PEM"));
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn http_body_decoder_handles_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        assert_eq!(decode_http_body(plain).unwrap(), b"{\"ok\":true}");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"ok\":t\r\n4\r\nrue}\r\n0\r\n\r\n";
        assert_eq!(decode_http_body(chunked).unwrap(), b"{\"ok\":true}");
    }

    #[test]
    fn tls_init_issue_and_status_end_to_end() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "lattice-tls-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let tls_dir = root.join("tls");
        let rt_dir = root.join("rt");
        fs::create_dir_all(&rt_dir).unwrap();

        let init_out = run_tls_init(
            &tls_dir,
            "p256",
            90,
            &["test.local".to_string(), "127.0.0.1".to_string()],
            false,
        )
        .expect("tls init succeeded");
        let init_str = serde_json::to_string(&init_out).unwrap();
        assert!(!init_str.contains("PRIVATE KEY"), "init must never print private keys");
        assert!(init_out["ca_fingerprint_sha256"].as_str().unwrap().len() == 64);

        // Verify 0600 permissions on private key files
        #[cfg(unix)]
        for fname in ["ca.key", "daemon.key", "ui.key", "cli.key"] {
            let mode = fs::metadata(tls_dir.join(fname)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{fname} must be mode 0600");
        }

        // Verify local PKI validation passes
        validate_local_pki_dir(&tls_dir).expect("validate_local_pki_dir succeeded");

        // Issue a peer certificate into a separate out-dir and verify ca.key is NOT copied
        let peer_dir = root.join("peer-out");
        let issue_out = run_tls_issue(
            &tls_dir,
            &peer_dir,
            "peer",
            Some("worker1"),
            &["worker1.local".to_string()],
            "ed25519",
            60,
            false,
        )
        .expect("tls issue succeeded");
        let issue_str = serde_json::to_string(&issue_out).unwrap();
        assert!(!issue_str.contains("PRIVATE KEY"), "issue must never print private keys");
        assert!(peer_dir.join("ca.crt").exists());
        assert!(peer_dir.join("worker1.crt").exists());
        assert!(peer_dir.join("worker1.key").exists());
        assert!(!peer_dir.join("ca.key").exists(), "ca.key must NEVER be copied to out_dir");

        // Inspect status
        let status = collect_local_tls_status(&tls_dir, &rt_dir);
        let status_str = serde_json::to_string(&status).unwrap();
        assert!(!status_str.contains("PRIVATE KEY"), "status must never print private keys");
        assert_eq!(status["certs"]["ca"]["is_ca"], json!(true));
        assert_eq!(status["certs"]["daemon"]["expired"], json!(false));
        assert!(status["certs"]["daemon"]["days_until_expiry"].as_i64().unwrap() >= 88);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_creates_0700_and_rejects_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let unique = format!(
            "lattice-priv-dir-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let priv_dir = root.join("tls-import-dir");
        ensure_private_dir(&priv_dir).expect("ensure_private_dir creates dir");
        let mode = fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "tls_dir must have 0o700 permissions");

        let link_dir = root.join("tls-symlink");
        std::os::unix::fs::symlink(&priv_dir, &link_dir).unwrap();
        assert!(
            ensure_private_dir(&link_dir).is_err(),
            "ensure_private_dir must reject symlink"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_http_optional_mtls_safely_falls_back_to_primary_transport_on_handshake_failure() {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let unique = format!(
            "lattice-hub-mtls-fallback-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let rt_dir = root.join("rt");
        let pki_a = root.join("pki-a");
        let pki_b = root.join("pki-b");
        fs::create_dir_all(&rt_dir).unwrap();

        let _ = run_tls_init(&pki_a, "p256", 30, &[], true).expect("init pki_a");
        let _ = run_tls_init(&pki_b, "p256", 30, &[], true).expect("init pki_b");
        let (ca_a, srv_cert_a, srv_key_a) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&pki_a), "ui").expect("ui server pem");
        let srv_cfg_a = lattice_ipc::tls::build_mtls_server_config(&ca_a, &srv_cert_a, &srv_key_a)
            .expect("server tls cfg");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            // Primary loopback HTTP server (stands in for 127.0.0.1:<web_port>)
            let primary_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind primary http");
            let primary_port = primary_listener.local_addr().expect("addr").port();
            let primary_hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&primary_hits);

            let primary_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = primary_listener.accept().await else {
                        break;
                    };
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"ok":true,"transport":"primary"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            // 1. Dead (connection-refused) web_mtls_port with required=false -> falls back via hub_http_request_json!
            let dead_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind ephemeral dead port");
            let dead_port = dead_listener.local_addr().expect("dead addr").port();
            drop(dead_listener);

            let disc_dead = lattice_ipc::tls::MtlsDiscovery {
                version: 1,
                enabled: true,
                required: false,
                pqc_required: false,
                min_tls_version: "TLSv1.3".into(),
                bind: "127.0.0.1".into(),
                control_tls_port: dead_port,
                pty_tls_port: dead_port,
                web_mtls_port: Some(dead_port),
                unix_sockets_enabled: true,
                ca_fingerprint_sha256: "a".repeat(64),
                daemon_cert_fingerprint_sha256: "b".repeat(64),
                daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
                pid: std::process::id(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            };
            lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc_dead).unwrap();

            let (status1, body1) =
                hub_http_request_json(&rt_dir, primary_port, "GET", "/api/health", None)
                    .await
                    .expect("optional mTLS with dead web_mtls_port must safely fall back");
            assert_eq!(status1, 200);
            assert_eq!(body1["ok"], json!(true));
            assert_eq!(body1["transport"], json!("primary"));

            // 2. Live TLS 1.3 mTLS listener presenting CA A while CLI has CA B -> handshake fails, falls back!
            let bad_tls_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind bad tls");
            let bad_tls_port = bad_tls_listener.local_addr().expect("tls addr").port();
            let acceptor = TlsAcceptor::from(srv_cfg_a);
            let bad_tls_srv = tokio::spawn(async move {
                if let Ok((tcp, _)) = bad_tls_listener.accept().await {
                    let _ = acceptor.accept(tcp).await;
                }
            });

            let disc_mismatch = lattice_ipc::tls::MtlsDiscovery {
                web_mtls_port: Some(bad_tls_port),
                ..disc_dead
            };
            lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc_mismatch).unwrap();

            let (status2, body2) = hub_http_request_json_with_tls(
                &rt_dir,
                primary_port,
                "GET",
                "/api/health",
                None,
                Some(&pki_b),
            )
            .await
            .expect("optional mTLS with mismatched CA must safely fall back");
            assert_eq!(status2, 200);
            assert_eq!(body2["ok"], json!(true));
            assert_eq!(body2["transport"], json!("primary"));
            assert_eq!(primary_hits.load(Ordering::SeqCst), 2);

            let _ = bad_tls_srv.await;
            primary_srv.abort();
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_http_required_mtls_never_falls_back_and_fails_closed() {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let unique = format!(
            "lattice-hub-mtls-failclosed-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let rt_dir = root.join("rt");
        let pki_a = root.join("pki-a");
        let pki_b = root.join("pki-b");
        fs::create_dir_all(&rt_dir).unwrap();

        let _ = run_tls_init(&pki_a, "p256", 30, &[], true).expect("init pki_a");
        let _ = run_tls_init(&pki_b, "p256", 30, &[], true).expect("init pki_b");
        let (ca_a, srv_cert_a, srv_key_a) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&pki_a), "ui").expect("ui server pem");
        let srv_cfg_a = lattice_ipc::tls::build_mtls_server_config(&ca_a, &srv_cert_a, &srv_key_a)
            .expect("server tls cfg");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            let primary_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind primary http");
            let primary_port = primary_listener.local_addr().expect("addr").port();
            let primary_hits = Arc::new(AtomicUsize::new(0));
            let hits_c = Arc::clone(&primary_hits);

            let primary_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = primary_listener.accept().await else {
                        break;
                    };
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"ok":true,"transport":"primary"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            // 1. Dead web_mtls_port with required=true -> MUST FAIL CLOSED, never touch primary_port
            let dead_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind dead port");
            let dead_port = dead_listener.local_addr().expect("dead addr").port();
            drop(dead_listener);

            let disc_req_dead = lattice_ipc::tls::MtlsDiscovery {
                version: 1,
                enabled: true,
                required: true,
                pqc_required: false,
                min_tls_version: "TLSv1.3".into(),
                bind: "127.0.0.1".into(),
                control_tls_port: dead_port,
                pty_tls_port: dead_port,
                web_mtls_port: Some(dead_port),
                unix_sockets_enabled: false,
                ca_fingerprint_sha256: "a".repeat(64),
                daemon_cert_fingerprint_sha256: "b".repeat(64),
                daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
                pid: std::process::id(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            };
            lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc_req_dead).unwrap();

            let err1 = hub_http_request_json(&rt_dir, primary_port, "GET", "/api/health", None).await;
            assert!(
                err1.is_err(),
                "required mTLS with dead web_mtls_port must fail closed"
            );
            assert_eq!(
                primary_hits.load(Ordering::SeqCst),
                0,
                "fail-closed mTLS must NEVER contact primary plaintext HTTP server"
            );

            // 2. Mismatched CA on live TLS listener with required=true -> MUST FAIL CLOSED
            let bad_tls_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind bad tls");
            let bad_tls_port = bad_tls_listener.local_addr().expect("tls addr").port();
            let acceptor = TlsAcceptor::from(srv_cfg_a);
            let bad_tls_srv = tokio::spawn(async move {
                if let Ok((tcp, _)) = bad_tls_listener.accept().await {
                    let _ = acceptor.accept(tcp).await;
                }
            });

            let disc_req_mismatch = lattice_ipc::tls::MtlsDiscovery {
                web_mtls_port: Some(bad_tls_port),
                ..disc_req_dead
            };
            lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc_req_mismatch).unwrap();

            let err2 = hub_http_request_json_with_tls(
                &rt_dir,
                primary_port,
                "GET",
                "/api/health",
                None,
                Some(&pki_b),
            )
            .await;
            assert!(
                err2.is_err(),
                "required mTLS with mismatched CA must fail closed"
            );
            assert_eq!(
                primary_hits.load(Ordering::SeqCst),
                0,
                "fail-closed mTLS must NEVER fall back to primary plaintext HTTP server"
            );

            let _ = bad_tls_srv.await;
            primary_srv.abort();
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn direct_tls_test_reports_primary_transport_fallback_health_when_mtls_fails() {
        use std::net::{Ipv4Addr, SocketAddr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let unique = format!(
            "lattice-tls-direct-fallback-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let pki_a = root.join("pki-a");
        let pki_b = root.join("pki-b");

        let _ = run_tls_init(&pki_a, "p256", 30, &[], true).expect("init pki_a");
        let _ = run_tls_init(&pki_b, "p256", 30, &[], true).expect("init pki_b");
        let (ca_a, srv_cert_a, srv_key_a) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&pki_a), "daemon").expect("server pem");
        let srv_cfg_a = lattice_ipc::tls::build_mtls_server_config(&ca_a, &srv_cert_a, &srv_key_a)
            .expect("server tls cfg");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        rt.block_on(async {
            // Healthy primary HTTP server responding 200 OK to GET /api/health
            let primary_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind primary");
            let primary_port = primary_listener.local_addr().expect("primary addr").port();
            let primary_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = primary_listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            // Live mTLS server with CA A
            let mtls_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind mtls");
            let mtls_port = mtls_listener.local_addr().expect("mtls addr").port();
            let acceptor = TlsAcceptor::from(srv_cfg_a);
            let mtls_srv = tokio::spawn(async move {
                for _ in 0..2 {
                    if let Ok((tcp, _)) = mtls_listener.accept().await {
                        let _ = acceptor.accept(tcp).await;
                    }
                }
            });

            // 1. Handshake fails (CA B vs CA A) + healthy primary_port -> fail-shut by default:
            //    ok: false, primary_transport_ok: true, fallback_available: false (no automatic fallback!)
            let mismatch_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port: mtls_port,
                fallback_port: Some(primary_port),
                ca: Some(pki_b.join("ca.crt")),
                cert: Some(pki_b.join("cli.crt")),
                key: Some(pki_b.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: None,
                pqc_required: false,
            })
            .await
            .expect("direct test returns structured result");
            assert_eq!(mismatch_res["ok"], json!(false));
            assert_eq!(mismatch_res["primary_transport_ok"], json!(true));
            assert_eq!(
                mismatch_res["fallback_available"],
                json!(false),
                "mTLS ON defaults to fail-shut with no fallback unless mtls_required is turned off"
            );
            assert_eq!(
                mismatch_res["fallback_transport"],
                json!(format!("http://127.0.0.1:{primary_port}"))
            );
            assert!(
                !print_mtls_test_result(&mismatch_res, false).expect("print_mtls_test_result"),
                "failed mTLS test must still return ok=false for non-zero exit code"
            );

            // 2. Same handshake failure when pqc_required=true -> fallback_available MUST be false
            let strict_pqc_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port: mtls_port,
                fallback_port: Some(primary_port),
                ca: Some(pki_b.join("ca.crt")),
                cert: Some(pki_b.join("cli.crt")),
                key: Some(pki_b.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: None,
                pqc_required: true,
            })
            .await
            .expect("direct test strict pqc result");
            assert_eq!(strict_pqc_res["ok"], json!(false));
            assert_eq!(strict_pqc_res["fallback_available"], json!(false));

            // 3. Port refused on mTLS port + healthy primary_port -> fail-shut by default:
            //    ok: false, primary_transport_ok: true, fallback_available: false (no automatic fallback!)
            let dead_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind dead");
            let dead_port = dead_listener.local_addr().expect("dead addr").port();
            drop(dead_listener);

            let refused_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port: dead_port,
                fallback_port: Some(primary_port),
                ca: Some(pki_a.join("ca.crt")),
                cert: Some(pki_a.join("cli.crt")),
                key: Some(pki_a.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: None,
                pqc_required: false,
            })
            .await
            .expect("refused port returns structured result");
            assert_eq!(refused_res["ok"], json!(false));
            assert_eq!(refused_res["primary_transport_ok"], json!(true));
            assert_eq!(refused_res["fallback_available"], json!(false));

            // 4. Port refused on both mTLS and fallback port -> primary_transport_ok: false, fallback_available: false
            let both_dead_res = run_direct_mtls_test(DirectMtlsTestOpts {
                host: "127.0.0.1".to_string(),
                port: dead_port,
                fallback_port: Some(dead_port),
                ca: Some(pki_a.join("ca.crt")),
                cert: Some(pki_a.join("cli.crt")),
                key: Some(pki_a.join("cli.key")),
                dir: None,
                server_name: Some("localhost".to_string()),
                fingerprint: None,
                pqc_required: false,
            })
            .await
            .expect("both dead returns structured result");
            assert_eq!(both_dead_res["ok"], json!(false));
            assert_eq!(both_dead_res["primary_transport_ok"], json!(false));
            assert_eq!(both_dead_res["fallback_available"], json!(false));

            let _ = mtls_srv.await;
            primary_srv.abort();
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_session_runtime_dir_keeps_macos_sun_path_within_103_bytes() {
        let long_state = Path::new("/Users/very-long-macos-username/Library/Application Support");
        let rt_root = Path::new("/tmp/lattice-501");
        let sess = "my-very-long-session-name-that-would-overflow-macos-sun-path-104";
        let candidate = long_state.join("lattice/sessions").join(sess).join("run");
        assert!(candidate.join("control.sock").as_os_str().len() > 103);

        let compacted = compact_session_runtime_dir_for_sun_path(&candidate, rt_root, sess, 103);
        assert!(
            compacted.join("control.sock").as_os_str().len() <= 103,
            "compacted socket path exceeded 103 bytes: {}",
            compacted.display()
        );
        assert!(compacted.starts_with(rt_root.join("s")));

        let short_candidate = Path::new("/tmp/short/run");
        assert_eq!(
            compact_session_runtime_dir_for_sun_path(short_candidate, rt_root, "s1", 103),
            short_candidate
        );
    }

    #[test]
    fn is_policy_denial_error_detects_403_and_file_policy_keys() {
        assert!(is_policy_denial_error(
            "HTTP 403: Blocked by local Mesh RBAC policy (files_upload=off)"
        ));
        assert!(is_policy_denial_error(
            "download failed (HTTP 403): forbidden (policy_key=files_download)"
        ));
        assert!(!is_policy_denial_error(
            "cannot connect to Lattice Web API: Connection refused"
        ));
    }

    #[test]
    fn check_rpc_error_fails_on_non_null_error_and_succeeds_otherwise() {
        let ok_resp = json!({ "jsonrpc": "2.0", "id": 1, "result": { "ok": true } });
        assert!(check_rpc_error(&ok_resp).is_ok());

        let null_err = json!({ "jsonrpc": "2.0", "id": 1, "error": null, "result": {} });
        assert!(check_rpc_error(&null_err).is_ok());

        let err_resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32004, "message": "secret not found" }
        });
        let err = check_rpc_error(&err_resp).unwrap_err();
        assert!(err.to_string().contains("secret not found"));
    }

    #[test]
    fn cli_help_text_matches_actual_flags_and_policy_count() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let mut root = Cli::command();
                let root_help = root.render_long_help().to_string();
                assert!(root_help.contains("(17 features)"));
                assert!(!root_help.contains("(14 features)"));

                let adapter_cmd = root
                    .find_subcommand_mut("adapter")
                    .expect("adapter subcommand");
                let create_cmd = adapter_cmd
                    .find_subcommand_mut("create")
                    .expect("adapter create subcommand");
                let create_help = create_cmd.render_long_help().to_string();
                assert!(create_help.contains("(follow_redirects, max_redirects, same_origin_only)"));
                assert!(create_help.contains("(mode, next_cursor_path, cursor_param, max_pages, ...)"));

                // Verify `lattice up` / `start` and `lattice stop` / `down` parse cleanly
                let up_cli = Cli::try_parse_from(["lattice", "up", "--json"]).unwrap();
                assert!(matches!(
                    up_cli.command,
                    Some(Commands::Up {
                        port: None,
                        regenerate: false,
                        profile: None,
                        ..
                    })
                ));
                assert!(up_cli.json);

                let up_mtls_cli =
                    Cli::try_parse_from(["lattice", "up", "--mtls", "--label", "aws-test"]).unwrap();
                assert!(matches!(
                    up_mtls_cli.command,
                    Some(Commands::Up {
                        mtls: true,
                        mtls_port: None,
                        ..
                    })
                ));

                let start_cli =
                    Cli::try_parse_from(["lattice", "start", "--port", "3479", "--regenerate", "--profile", "work"])
                        .unwrap();
                assert!(matches!(
                    start_cli.command,
                    Some(Commands::Up {
                        port: Some(3479),
                        mtls: false,
                        regenerate: true,
                        profile: Some(_),
                        ..
                    })
                ));

                let stop_cli = Cli::try_parse_from(["lattice", "stop", "--json"]).unwrap();
                assert!(matches!(stop_cli.command, Some(Commands::Stop { force: false })));
                assert!(stop_cli.json);

                let down_cli = Cli::try_parse_from(["lattice", "down", "--force"]).unwrap();
                assert!(matches!(down_cli.command, Some(Commands::Stop { force: true })));

                let host_stop = Cli::try_parse_from(["lattice", "host", "stop"]).unwrap();
                assert!(matches!(
                    host_stop.command,
                    Some(Commands::Host {
                        action: Some(HostAction::Stop)
                    })
                ));

                // `lattice tls enable` defaults to fail-shut (allow_fallback: false -> mtls_required: true)
                let tls_en = Cli::try_parse_from(["lattice", "tls", "enable"]).unwrap();
                assert!(matches!(
                    tls_en.command,
                    Some(Commands::Tls {
                        action: TlsAction::Enable {
                            required: false,
                            allow_fallback: false,
                            ..
                        }
                    })
                ));
                let tls_fb =
                    Cli::try_parse_from(["lattice", "tls", "enable", "--allow-fallback"]).unwrap();
                assert!(matches!(
                    tls_fb.command,
                    Some(Commands::Tls {
                        action: TlsAction::Enable {
                            required: false,
                            allow_fallback: true,
                            ..
                        }
                    })
                ));

                // Per-computer self-hosted DERP flags on tailcat join/forward/ping & machines add
                let tc_join = Cli::try_parse_from([
                    "lattice", "tailcat", "join", "aws-priv", "tc123",
                    "--derp-mode", "private", "--derp-server", "aws-derp",
                ])
                .unwrap();
                assert!(matches!(
                    tc_join.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Join {
                            derp_mode: Some(_),
                            derp_server: Some(_),
                            ..
                        }
                    })
                ));
                let tc_fwd = Cli::try_parse_from([
                    "lattice", "tailcat", "forward", "tc123", "13478:3478",
                    "--derp-mode", "hybrid", "--derp-server", "aws-derp",
                ])
                .unwrap();
                assert!(matches!(
                    tc_fwd.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Forward {
                            derp_mode: Some(_),
                            derp_server: Some(_),
                            ..
                        }
                    })
                ));
                let tc_ping = Cli::try_parse_from([
                    "lattice", "tailcat", "ping", "tc123",
                    "--derp-mode", "private", "--derp-server", "aws-derp",
                ])
                .unwrap();
                assert!(matches!(
                    tc_ping.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Ping {
                            derp_mode: Some(_),
                            derp_server: Some(_),
                            ..
                        }
                    })
                ));
                let mach_add = Cli::try_parse_from([
                    "lattice", "machines", "add", "aws-priv", "--tailcat", "tc123",
                    "--derp-mode", "private", "--derp-server", "aws-derp",
                ])
                .unwrap();
                assert!(matches!(
                    mach_add.command,
                    Some(Commands::Machines {
                        action: MachinesAction::Add {
                            derp_mode: Some(_),
                            derp_server: Some(_),
                            ..
                        }
                    })
                ));

                // 4 super-options on `lattice up` + backwards-compat `--mtls`/`--derp`/`--tailcat-hosted`
                let up_secure = Cli::try_parse_from(["lattice", "up", "secure"]).unwrap();
                assert!(matches!(
                    up_secure.command,
                    Some(Commands::Up {
                        mode: Some(UpPreset::Secure),
                        self_hosted: None,
                        ..
                    })
                ));
                let up_self_hosted = Cli::try_parse_from([
                    "lattice",
                    "up",
                    "--self-hosted",
                    "https://derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    up_self_hosted.command,
                    Some(Commands::Up {
                        mode: None,
                        self_hosted: Some(_),
                        mtls: false,
                        ..
                    })
                ));
                let up_sec_self = Cli::try_parse_from([
                    "lattice",
                    "up",
                    "secure",
                    "--self-hosted",
                    "https://derp.example.com:8443",
                    "--ca",
                    "/tmp/derp-ca.pem",
                    "--pin",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ])
                .unwrap();
                assert!(matches!(
                    up_sec_self.command,
                    Some(Commands::Up {
                        mode: Some(UpPreset::Secure),
                        self_hosted: Some(_),
                        ca: Some(_),
                        pin: Some(_),
                        ..
                    })
                ));
                let up_comp = Cli::try_parse_from([
                    "lattice",
                    "up",
                    "--mtls",
                    "--derp",
                    "https://derp.example.com:8443",
                    "--derp-ca",
                    "/tmp/derp-ca.pem",
                    "--derp-pin",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ])
                .unwrap();
                assert!(matches!(
                    up_comp.command,
                    Some(Commands::Up {
                        mtls: true,
                        self_hosted: Some(_),
                        ca: Some(_),
                        pin: Some(_),
                        ..
                    })
                ));

                // Top-level 1-command `lattice join` across all 4 variants + prefix extraction
                let top_join = Cli::try_parse_from([
                    "lattice",
                    "join",
                    "prod",
                    "tc123",
                    "--self-hosted",
                    "https://derp.example.com:8443",
                    "--mtls-bundle",
                    "ltmtls1:abc",
                ])
                .unwrap();
                assert!(matches!(
                    top_join.command,
                    Some(Commands::Join {
                        self_hosted: Some(_),
                        mtls_bundle: Some(_),
                        ..
                    })
                ));
                assert_eq!(
                    extract_token_with_prefix("  Address : tcABC_123  ", "tc"),
                    "tcABC_123"
                );
                assert_eq!(
                    extract_token_with_prefix("Client cert : ltmtls1:xyz-9", "ltmtls1:"),
                    "ltmtls1:xyz-9"
                );

                // Clean 2-tier `-h` / `--help` on `lattice up` and `lattice join` (no walls of text!)
                let up_cmd = root.find_subcommand_mut("up").expect("up subcommand");
                let up_short_help = up_cmd.render_help().to_string();
                let up_long_help = up_cmd.render_long_help().to_string();
                assert!(up_short_help.contains("MODES:"));
                assert!(up_short_help.contains("lattice up secure --self-hosted <url>"));
                assert!(up_short_help.contains("Advanced Options:"));
                assert!(up_short_help.lines().count() <= 30, "up -h too verbose:\n{up_short_help}");
                assert!(up_long_help.contains("Advanced Options:"));

                let join_cmd = root.find_subcommand_mut("join").expect("join subcommand");
                let join_short_help = join_cmd.render_help().to_string();
                let join_long_help = join_cmd.render_long_help().to_string();
                assert!(join_short_help.contains("--self-hosted"));
                assert!(join_short_help.contains("--mtls-bundle"));
                assert!(join_short_help.lines().count() <= 25, "join -h too verbose:\n{join_short_help}");
                assert!(join_long_help.contains("Advanced Options:"));

                let serve_alias = Cli::try_parse_from([
                    "lattice",
                    "tailcat",
                    "serve",
                    "--tailcat-hosted",
                    "derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    serve_alias.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Serve { derp: Some(_), .. }
                    })
                ));
                let join_alias = Cli::try_parse_from([
                    "lattice",
                    "tailcat",
                    "join",
                    "aws-priv",
                    "tc123",
                    "--derp",
                    "https://derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    join_alias.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Join { derp: Some(_), .. }
                    })
                ));
                let fwd_alias = Cli::try_parse_from([
                    "lattice",
                    "tailcat",
                    "forward",
                    "tc123",
                    "13478:3478",
                    "--tailcat-hosted",
                    "derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    fwd_alias.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Forward { derp: Some(_), .. }
                    })
                ));
                let ping_alias = Cli::try_parse_from([
                    "lattice",
                    "tailcat",
                    "ping",
                    "tc123",
                    "--derp",
                    "derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    ping_alias.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Ping { derp: Some(_), .. }
                    })
                ));
                let mach_alias = Cli::try_parse_from([
                    "lattice",
                    "machines",
                    "add",
                    "aws-priv",
                    "--tailcat",
                    "tc123",
                    "--tailcat-hosted",
                    "https://derp.example.com:8443",
                ])
                .unwrap();
                assert!(matches!(
                    mach_alias.command,
                    Some(Commands::Machines {
                        action: MachinesAction::Add { derp: Some(_), .. }
                    })
                ));
                // Strict fail-shut: --derp with --derp-mode hybrid MUST be rejected
                assert!(
                    resolve_strict_derp_cli_options(
                        Some("https://derp.example.com:8443"),
                        None,
                        None,
                        None,
                        Some("hybrid"),
                        None,
                    )
                    .is_err()
                );

                // Authenticated self-hosted DERP CLI flags (`--derp-key`, `--derp-key-file`, `derp add`, `derp test`)
                let up_auth = Cli::try_parse_from([
                    "lattice",
                    "up",
                    "secure",
                    "--self-hosted",
                    "https://derp.omni-project.com",
                    "--derp-key",
                    "secret-token-1",
                ])
                .unwrap();
                assert!(matches!(
                    up_auth.command,
                    Some(Commands::Up {
                        mode: Some(UpPreset::Secure),
                        self_hosted: Some(_),
                        derp_key: Some(_),
                        ..
                    })
                ));
                let join_auth = Cli::try_parse_from([
                    "lattice",
                    "join",
                    "omni-box",
                    "tc123",
                    "--self-hosted",
                    "https://derp.omni-project.com",
                    "--derp-key-file",
                    "/tmp/derp.key",
                ])
                .unwrap();
                assert!(matches!(
                    join_auth.command,
                    Some(Commands::Join {
                        self_hosted: Some(_),
                        derp_key_file: Some(_),
                        ..
                    })
                ));
                let derp_add_auth = Cli::try_parse_from([
                    "lattice",
                    "tailcat",
                    "derp",
                    "add",
                    "omni",
                    "--host",
                    "derp.omni-project.com",
                    "--auth-key",
                    "secret-token-1",
                    "--auth-header",
                    "X-DERP-Key",
                    "--derp-path",
                    "/relay/derp",
                    "--client-cert",
                    "/tmp/c.crt",
                    "--client-key",
                    "/tmp/c.key",
                ])
                .unwrap();
                assert!(matches!(
                    derp_add_auth.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Derp {
                            action: TailcatDerpAction::Add {
                                auth_key: Some(_),
                                auth_header: Some(_),
                                derp_path: Some(_),
                                client_cert: Some(_),
                                client_key: Some(_),
                                ..
                            }
                        }
                    })
                ));
                let derp_test_cli = Cli::try_parse_from([
                    "lattice", "tailcat", "derp", "test", "omni",
                ])
                .unwrap();
                assert!(matches!(
                    derp_test_cli.command,
                    Some(Commands::Tailcat {
                        action: TailcatAction::Derp {
                            action: TailcatDerpAction::Test { .. }
                        }
                    })
                ));

                // Non-disruptive full-pane read flags on pane read & agent read
                let pr = Cli::try_parse_from([
                    "lattice", "pane", "read", "w1:t1:p1",
                    "--source", "recent-unwrapped", "--lines", "100", "--offset", "5", "--ansi",
                ])
                .unwrap();
                assert!(matches!(
                    pr.command,
                    Some(Commands::Pane {
                        action: PaneAction::Read {
                            source: Some(_),
                            lines: Some(100),
                            offset: Some(5),
                            ansi: true,
                            harvest_alt_screen: false,
                            ..
                        }
                    })
                ));
                let ar = Cli::try_parse_from([
                    "lattice", "agent", "read", "w1:t1:p1", "--all",
                ])
                .unwrap();
                assert!(matches!(
                    ar.command,
                    Some(Commands::Agent {
                        action: AgentAction::Read {
                            all: true,
                            harvest_alt_screen: false,
                            ..
                        }
                    })
                ));
            })
            .expect("spawn help-check thread")
            .join()
            .expect("help-check thread panicked");
    }

    #[test]
    fn install_builtin_lattice_skill_writes_managed_skill_and_preserves_custom_skill() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "lattice_skill_install_{}_{}",
            std::process::id(),
            nanos
        ));
        let installed = install_builtin_lattice_skill(&tmp);
        assert_eq!(installed.len(), 1);
        let skill_path = tmp.join(".agents/skills/lattice/SKILL.md");
        let content = std::fs::read_to_string(&skill_path).unwrap();
        assert!(content.contains("<!-- lattice-builtin-skill:"));
        assert!(content.contains("inbox_peek"));
        assert!(content.contains("wait_ms"));

        // Replace with a user-customized skill -> must NOT be overwritten on subsequent install
        std::fs::write(&skill_path, "# My Custom User Lattice Skill\n").unwrap();
        let installed2 = install_builtin_lattice_skill(&tmp);
        assert!(installed2.is_empty());
        assert_eq!(
            std::fs::read_to_string(&skill_path).unwrap(),
            "# My Custom User Lattice Skill\n"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
