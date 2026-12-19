# Lattice v1 MVP Quickstart Guide

This guide walks you through using the **Lattice v1 MVP** (one `lattice` binary: the authoritative daemon, `lattice daemon`, plus the detachable multi-tab Ratatui TUI & CLI).

---

## 1. One-Command Launch (`lattice`)

`lattice` is installed on your `PATH` (via [`scripts/install.sh`](../../scripts/install.sh), or the dev wrapper [`scripts/lattice`](../../scripts/lattice) symlinked into `~/.local/bin/`). The daemon is built into it.

Just type:

```bash
lattice
```

What typing bare `lattice` does automatically:
1. **Auto-builds if newer source exists:** Checks Cargo manifests, Rust sources, JSON Schemas, and starter bundle YAML files against `target/debug/.lattice-build-stamp` (~10 ms when unchanged; runs `cargo build --workspace` automatically whenever anything changed).
2. **Auto-starts the daemon if not running:** Spawns `lattice daemon start --load-examples` cleanly detached in its own OS session (`setsid`, logging to `<runtime_dir>/lattice-daemon.log`), registers the 3 starter Agent Bundles, and immediately launches the **real native interactive `codex` (or `opencode`) TUI** inside the Orchestrator Seat PTY with `LATTICE_ENV=1`, `LATTICE_RUNTIME_DIR`, `PATH`, and the full Lattice Orchestrator Skill (`lattice --skill`).
3. **Opens the detachable TUI immediately** — or reattaches seamlessly if the daemon is already running (`AT-02`).

Stop the background daemon anytime:

```bash
lattice daemon stop
```

---

## 2. Multi-Tab TUI Navigation (No `Fx` Keys Needed)

Top Navigation Bar: **`Orchestrator`** │ **`Graph`** │ **`Catalog`** │ **`Escalations`** │ **`Settings`**

| Control | Action |
| --- | --- |
| `Ctrl+↑` (or `↑` from the top row of any tab) | Focus the **Top Nav Bar** |
| `←` / `→` *(on Nav Bar)* | Switch tabs smoothly |
| `↓` / `Enter` *(on Nav Bar)* | Enter the active tab |
| `Ctrl+←` / `Ctrl+→` *(or `Alt+←/→`)* | Instant tab switch from anywhere (including inside a live PTY) |
| **Mouse Click** | Click any Top Nav Tab, Graph Run Sub-Tab, Graph Node Box, or action button |
| `Ctrl-b d` *(or click `[Detach]`)* | **Detach cleanly** without stopping `lattice daemon`, the live Orchestrator PTY, or any Bundle Runs (`AT-02`) |

### The 5 Tabs

1. **`Orchestrator` (Default):**
   - Full-pane **real interactive `codex` (or `opencode`) TUI** running inside a daemon-owned POSIX PTY (`orchestrator:main`), streamed live over `pty.sock` with full colors, cursor, and dynamic resize.
   - Auto-bootstrapped on daemon start with `LATTICE_ENV=1` and the Lattice Orchestrator Skill (`lattice --skill`) so it discovers and launches registered Agent Bundles via the `lattice` CLI (Herdr-style).
2. **`Graph` (Separate Tab, Sub-Tabbed by Running Bundles):**
   - Top sub-tab bar lists each Bundle Run (`←`/`→` or mouse click to switch runs).
   - Full-height **Actual 2D Visual Execution Graph (`AT-10`)** with topological step boxes, parallel fork/join lanes, right-gutter cycle guard loop rails (`↺1/3`), and **per-tool-call icons stamped directly onto active nodes** (`⚙` bash, `✎` edit, `◎` search, `⚡` lattice, `◈` mcp, `∿` think, `✦` reply).
   - **Click any step node (or `↑`/`↓` + `Enter`)** to open a **Live Agent Session Pane** for that Seat (or drill into a nested child Bundle Run) with live ANSI PTY output, `[Ctrl+t]` Transcript toggle, `[Ctrl+o]` Interactive TUI Takeover, and `[Ctrl+s]` Cross-Harness Seat Swap (`AT-04`).
3. **`Catalog`:**
   - Browse registered Agent Bundles with the full Blueprint inspector (roles, harnesses, permissions, graph steps).
   - Press **`r`** to **rename any bundle** directly in the TUI (persisted to SQLite); press **`Enter`** to launch a pinned Bundle Run manually (`L` loads built-in starters).
4. **`Escalations`:**
   - Answer pending Coordinator escalations (`AT-06`, press `r` or `Enter`), inspect Local OTel Traces (`CONV-02` explicit `unknown` when cost is omitted), and run always-on SQLite FTS5 keyword search (`/`).
5. **`Settings`:**
   - Live **Theme** switcher (`Midnight Cyan`, `Nord Frost`, `Amber Phosphor`, `Gruvbox Warm`, `Paper Monochrome`), **Orchestrator Harness** (`codex` / `opencode` / `mock` — switches & relaunches live PTY), **Default Worker Harness**, **Graph Animation** (`smooth` / `subtle` / `off`), and **Restart Orchestrator PTY** — all persisted to `<data_dir>/settings.json`.

---

## 3. Useful CLI & `agent-tui` Commands

```bash
# Print the Herdr-style Lattice Orchestrator skill
lattice --skill

# Validate / register / run / evaluate via CLI
lattice bundle list
lattice run start lattice.coding-pcr --harness mock --input repo=/home/coder/lattice --input "requirements=Test [mock:reject_once]"
lattice eval run lattice.coding-pcr

# Inspect & drive the live TUI programmatically via agent-tui
agent-tui run --cols 128 --rows 36 -- lattice
agent-tui screenshot --strip-ansi
```
