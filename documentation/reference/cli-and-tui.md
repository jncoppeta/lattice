# CLI & TUI Reference (`lattice`) (v1)

**Status:** Draft v1 (Active Reference — Stage 1 CLI Implemented; Stage 2 Interactive TUI Specified)  
**Binaries:** `lattice` (CLI, TUI, and daemon). Everything ships in the single `lattice` binary.  
**Governing ADRs:** [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), [ADR-0008](../decisions/0008-proposed-implementation-stack.md), [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md), [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md), [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md)

---

## 1. Binary Responsibilities (`CON-01`, `CON-02`, `CON-03`)

Lattice ships as **two components**: the `lattice` binary and the Web UI ([`web/`](../../web/)). There is no separate daemon binary ([ADR-0022](../decisions/0022-all-in-one-cli-host.md)).

| Component | Role | Lifecycle |
| --- | --- | --- |
| **`lattice daemon`** (inside `lattice`) | Authoritative background daemon owning SQLite WAL/FTS5 durable state, Bundle Registry, Execution Engine, Seats, PTYs, watchdogs, and Unix sockets (`control.sock`, `pty.sock`). | Long-lived local service; survives TUI disconnects and reconciles state on restart (`AT-02`, `AT-03`). Auto-started by the CLI/TUI from the same binary, so versions always match. |
| **`lattice`** (CLI/TUI) | Detachable native TUI (`ratatui 0.30.2`) and scriptable CLI client authenticating via `control.token` over `control.sock` and `pty.sock`. Also starts the host API and Tailcat for remote Web UIs. | Stateless with respect to execution truth; closing or crashing the TUI never interrupts active Bundle Runs (`CON-03`). |
| **Web UI** (`web/`) | Browser client and host API (`/api/*`, `/ws*`) on port 3478. The `lattice` binary embeds a headless copy of the host API for CLI-only computers. | Optional; the daemon runs without it (`CON-01`). |

`scripts/install.sh` installs the single `lattice` file. Use `lattice daemon`, not a separate daemon binary.

---

## 2. Daemon CLI (`lattice daemon`)

| Command | Description | Stage |
| --- | --- | --- |
| `lattice daemon start [--config <path>] [--data-dir <dir>] [--runtime-dir <dir>]` | Starts the daemon, ensures `0700` dirs, runs forward-only SQLite migrations (with `VACUUM INTO` backup), generates `0600` `control.token`, binds `control.sock` (`0600`) & `pty.sock` (`0600`), and runs startup crash reconciliation. | Stage 1 (Active) |
| `lattice daemon status [--runtime-dir <dir>]` | Checks `daemon.pid` and sends `system.ping` over `control.sock` to report live daemon health and protocol version. | Stage 1 (Active) |
| `lattice daemon stop [--runtime-dir <dir>]` | Requests graceful daemon shutdown (`SIGTERM` / drain active sockets, flush WAL checkpoint). | Stage 1 (Active) |
| `lattice daemon version` | Prints the daemon version, protocol version (`lattice.ipc/v1`), and schema version (`1`). | Stage 1 (Active) |

### Environment Overrides

- `LATTICE_CONFIG` — Path to global `config.yaml` ([`configuration.md`](./configuration.md)).
- `LATTICE_DATA_DIR` — Overrides default data directory (`state/`, `runs/`, `worktrees/`).
- `LATTICE_RUNTIME_DIR` — Overrides default `0700` runtime directory (`control.sock`, `pty.sock`, `control.token`, `daemon.pid`).

---

## 3. Client CLI (`lattice`)

Running `lattice` with no subcommand (or `lattice attach`) launches the interactive Ratatui TUI attached to the running daemon (`AT-02`). Subcommands execute non-interactive JSON-RPC 2.0 requests over `control.sock` (`role: "cli"`):

| Command | JSON-RPC Method(s) / Behavior | Stage |
| --- | --- | --- |
| `lattice` / `lattice attach` | Attaches interactive TUI to running `lattice daemon` (Orchestrator + Bundle Graph + Seat PTY panes). | Stage 2 |
| `lattice ping` | `system.ping` — verifies socket connectivity, `SO_PEERCRED`, and `control.token` auth. | Stage 1 (Active) |
| `lattice info` | `system.info` — prints daemon PID, version, enabled adapters, and active feature flags (`AT-08`). | Stage 1 (Active) |
| `lattice bundle validate <file.bundle.yaml>` | Runs local Stage 1 (YAML 1.2 + Draft 2020-12 JSON Schema) + Stage 2 (`VAL-01`–`VAL-05`) static graph/cycle validation without contacting daemon. | Stage 1 (Active) |
| `lattice bundle register <file.bundle.yaml>` | `registry.register` — validates and registers an immutable `(bundle_id, version)` in the Bundle Registry (`CON-06`). | Stage 1 (Active) |
| `lattice bundle list` | `registry.list` — lists discoverable Agent Bundles and latest versions. | Stage 1 (Active) |
| `lattice bundle show <bundle_id> [--version <ver>]` | `registry.get` — displays pinned bundle metadata and discovery criteria. | Stage 1 (Active) |
| `lattice run start <bundle_id> [--version <ver>] [--input key=val ...]` | `bundle.start` — starts a pinned Bundle Run and returns `run_id`. | Stage 1 (Active) |
| `lattice run get <run_id>` | `bundle.get` — displays run status, pinned version, outputs, and artifact refs. | Stage 1 (Active) |
| `lattice run graph <run_id>` | `bundle.graph.get` — renders a CLI text view of the Bundle Graph (nodes, statuses, cycle guard counts `k / max_iterations`). | Stage 1 (Active) |
| `lattice run cancel <run_id>` | `bundle.cancel` — cancels run and cascades cancellation to nested child runs (`ADR-0012`). | Stage 1 (Active) |
| `lattice seat list <run_id>` | `seat.list` — lists logical Seats, occupying harness, status, and mailbox depth. | Stage 2 |
| `lattice seat search <query> [--run <run_id>]` | `seat.transcript.query` — runs always-on SQLite FTS5 keyword search (`CON-10`, `AT-08`). | Stage 1 (Active) |
| `lattice seat swap <seat_id> --harness <codex\|opencode>` | `seat.swap_harness` — swaps harness inside persistent Seat with recorded `fidelity_tier` (`AT-04`). | Stage 3 |
| `lattice approval list` / `resolve <id> --approve\|--reject` | `approval.list` / `approval.resolve` — resolves pending Evaluator or review approvals. | Stage 4–6 |
| `lattice escalation respond <id> --message <text>` | `escalation.respond` — answers an open escalation and resumes the blocked Seat (`AT-06`). | Stage 4 |

All non-interactive subcommands support `--json` for machine-readable output.

### Targeting (`[m:]w:t:p`)

Every pane-target argument (`ask`, `tell`, `read`, `wait`, `reply --to`, `pane …`, `dag -t`, `watch start`) accepts these forms ([ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md)):

| Form | Example |
| --- | --- |
| Machine, workspace, tab, pane | `lattice tell laptop:w1:t2:p1 "rebase onto main"` |
| Any target on a machine | `lattice ask reviewer@devbox "status?"` |
| Local `w:t:p`, positional `1:2:1`, seat id, label, harness, `self` / `other` / `last` | `lattice read w1:t1:p1` |

| Command | What it does |
|---|---|
| `lattice agents --mesh [--all]` | Roster across every connected machine; the `TARGET` column is the `m:w:t:p` address. |
| `lattice whoami` | Your own pane's `m:w:t:p` address and this machine's identity. |
| `lattice machines mesh` | This machine's identity and every machine it can route to (`tunnel` = direct, `relay` = through a hub Web UI). |
| `lattice --machine <ref> <cmd>` | Runs any command on machine `<ref>` (a tunnel id, label, mesh name, or relayed machine). |

`last` and `lattice reply` work across machines. A message from another machine is tagged with the sender's `m:w:t:p`, and your reply goes back to that pane (or wakes the sender's waiting `ask`).

### Remote access: all-in-one host

`lattice` alone is enough to make a computer reachable from a Lattice Web UI anywhere ([ADR-0022](../decisions/0022-all-in-one-cli-host.md)). The binary embeds the daemon and the host API.

| Command | What it does |
|---|---|
| `lattice tailcat serve [--port N] [--regenerate]` | Starts the daemon and the host API on `127.0.0.1:N` (if not already running), asks the host to keep a Tailcat tunnel up, and prints the `tc…` address to paste into the Web UI. Returns; everything keeps running in the background. |
| `lattice tailcat serve --standalone [--port N]` | Same host startup, but runs the tunnel in the foreground. |
| `lattice tailcat serve --no-host` | Tunnel only (old behaviour). |
| `lattice up [--port N] [--regenerate] [--json]` | Resumes an established system service (systemd/launchd) if installed, otherwise starts a standalone Lattice service (daemon + host API + Tailcat) and prints the `tc…` tunnel token. Alias: `lattice start`. |
| `lattice stop [--force] [--json]` | Shuts down everything Lattice on this system (systemd/launchd services when targeting default runtime, standalone `tailcat serve`, host API, and daemon). Alias: `lattice down`. |
| `lattice tailcat stop` / `lattice host stop` / `lattice daemon stop` | Stop a single component (tunnel, host API, or daemon). |
| `lattice host start [--port N]` / `lattice host status` | Host API without Tailcat (for SSH remotes). |
| `lattice machines add … --remote-port N` / `lattice tailcat join … --remote-port N` | Connect to a remote whose host listens on `N`. |

Ports. The default Lattice port is **3478** on both sides.

| Setting | Default | Change it with |
|---|---|---|
| Port this computer's Web UI / host API listens on | 3478 | Web UI: gear menu → **Network & ports** (or `PORT`). CLI: `--port`, or global `--web-port` / `LATTICE_WEB_PORT`. Pass `--web-port` to the CLI after changing the Web UI port. |
| Port a remote computer's host listens on | 3478 | Web UI: per connection in **Add computer**, default in **Network & ports**. CLI: `--remote-port` / `LATTICE_REMOTE_PORT`. |
| Tailcat UDP port (WireGuard/disco) | 3478, random if busy | `LATTICE_TAILCAT_UDP_PORT` (`0` = random). |

The host API binds loopback only. Tailcat and SSH reach it locally on that computer.

Build note: `build.rs` compiles `web/server.mjs` with Bun and embeds it. Without Bun the build prints a warning and `lattice` looks for a `lattice-host` binary next to itself. `LATTICE_HOST_BIN=<file>` embeds a prebuilt host; `LATTICE_EMBED_HOST=0` skips embedding.

---

## 4. Interactive TUI Architecture & Keybindings (Stage 2, `AT-02` & `AT-10`)

Built with `ratatui 0.30.2` (`ADR-0019`), subscribing to `bundle.graph.subscribe` on `control.sock` and attaching live Seats over `pty.sock` (`SCREEN_SNAPSHOT` / `SCREEN_DIFF`):

### Default Split-Pane Workspace

```text
+----------------------------------+----------------------------------------------+
| Bundle Graph (AT-10)             | Active Pane: Orchestrator / Selected Seat    |
|  lattice.coding-pcr v1.0.0       |  [Live PTY via alacritty_terminal OR         |
|  [PASSED]  plan (planner)        |   Structured Transcript view on exited Seat] |
|     | on_pass                    |                                              |
|  [RUNNING] implement (coder)     |                                              |
|     | on_pass    ^ on_reject 1/3 |                                              |
|  [PENDING] review (reviewer)     |                                              |
+----------------------------------+----------------------------------------------+
| Pending Escalations & Approvals  | Status: connected | run_01 | F1 Help | ^D Det|
+----------------------------------+----------------------------------------------+
```

### Required TUI Views & Navigation (`AT-02`, `AT-10`)

- **Orchestrator Pane:** Persistent conversational pane for discovering/launching Agent Bundles and responding to bubbled escalations.
- **Live Bundle Graph Pane (`AT-10`):** Renders nodes (`step_id`, `kind`, `seat`, live status color), edges (`on_pass`, `on_reject` annotated with live `iterations / max_iterations`, `on_failure`), concurrent `parallel` fork/join containers, and expandable `bundle` nodes drilling into nested Bundle Runs.
- **Seat Pane (Live PTY vs. Transcript):** Selecting an active `agent` node attaches its live PTY stream over `pty.sock`; selecting an exited Seat opens its persisted structured transcript (never loses history on process exit).
- **Artifact & Approval Drawer:** Lists per-run artifact links (`runs/<run_id>/artifacts/<name>`) and pending approvals/escalations.

### Standard Keybindings

| Keybinding | Action |
| --- | --- |
| `Ctrl-b d` (or `F10`) | Detach TUI cleanly without interrupting running Agent Bundles (`AT-02`). |
| `Tab` / `Shift-Tab` | Cycle focus across Bundle Graph, Active Pane, and Escalations/Approvals. |
| `j` / `k` or `Up` / `Down` | Navigate nodes in Bundle Graph or items in Approval/Seat lists. |
| `Enter` | Focus selected Seat PTY/transcript pane, or drill into selected Nested Bundle Graph. |
| `Esc` / `Backspace` | Return from nested child Bundle Graph to parent Bundle Graph (or exit PTY input pass-through). |
| `t` | Toggle active Seat view between **Live PTY** and **Structured Transcript** (`CON-02`). |
| `/` | Always-on FTS5 keyword search across persisted transcripts (`CON-10`). |
| `s` | Open harness swap dialog for focused Seat (`AT-04`). |
| `?` / `F1` | Toggle keybinding help overlay. |
