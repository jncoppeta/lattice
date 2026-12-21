<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="web/static/brand/lockup-horizontal-dark.svg">
    <img src="web/static/brand/lockup-horizontal-light.svg" alt="Lattice" width="320">
  </picture>
</p>

<p align="center">
  <strong>Local-first seats, multi-machine mesh, and native automation for coding agents.</strong><br>
  One Rust daemon owns every terminal, queue, trace, and policy. The TUI, Web UI, and CLI attach to the same live sessions.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/version-v0.2.9-111827?style=flat-square" alt="v0.2.9">
  <img src="https://img.shields.io/badge/rust-1.90%2B-111827?style=flat-square" alt="Rust 1.90+">
  <img src="https://img.shields.io/badge/storage-Fjall%20LSM%20(pure%20Rust)-111827?style=flat-square" alt="Fjall LSM">
  <img src="https://img.shields.io/badge/transport-PQC%20TLS%201.3%20%C2%B7%20X25519MLKEM768-0f766e?style=flat-square" alt="PQC TLS 1.3">
  <img src="https://img.shields.io/badge/CVEs-0%20(Grype%20gated)-15803d?style=flat-square" alt="0 CVEs">
  <img src="https://img.shields.io/badge/platforms-Linux%20%C2%B7%20macOS-111827?style=flat-square" alt="Linux & macOS">
</p>

<p align="center">
  <a href="#tui">TUI</a> &middot;
  <a href="#web-ui">Web UI</a> &middot;
  <a href="#what-makes-lattice-unique">What Makes It Unique</a> &middot;
  <a href="#features">Features</a> &middot;
  <a href="#quick-start">Quick Start</a> &middot;
  <a href="#multi-machine-mesh">Multi-Machine Mesh</a> &middot;
  <a href="#security--policy-controls">Security</a>
</p>

---

## TUI

![Lattice TUI with left workspace sidebar, split panes, and Mesh RBAC Policy table](docs/images/tui.png)

`lattice` attaches directly to the daemon with a collapsible workspace sidebar, draggable 1-cell split borders, mouse & right-click pane actions, agent status tracking, and themes. Detach with `Ctrl-b d` — every seat keeps running.

---

## Web UI

![Lattice Web UI showing workspaces sidebar, live terminal, and integrated File Explorer](docs/images/web.png)

The browser client joins the **exact same daemon session** from desktop or mobile — bringing split terminals, drag-and-drop File Explorer, live metrics, Traces & Evals, and one-click upgrades, tuned for fast reconnects even on Slow 4G.

![Lattice Web UI showing a live per-pane Task DAG alongside the 16-toggle Mesh RBAC Policy CLI](docs/images/web-dag.png)

Per-pane **Live Task DAGs** (`lattice dag`) render real-time progress, dependencies, and rework states side-by-side with your shells and coding agents.

---

## What Makes Lattice Unique

| Pillar | How Lattice Does It |
| --- | --- |
| **One Daemon, Every Surface** | TUI, Desktop Web, Mobile Web, and CLI attach to the same live PTY seats. Disconnect, reboot the browser, or switch devices without dropping a running agent. |
| **Zero-Script Agent Infrastructure** | Multi-lane durable queues, automation loops, declarative flows, signed HTTP webhooks, API adapters (REST / GraphQL / Protobuf), and an encrypted Vault are built directly into `lattice` — no Redis, Postgres, or glue scripts required. |
| **Post-Quantum Multi-Machine Mesh** | Connect laptops, servers, and cloud nodes behind NAT/CGNAT over outbound-only Tailcat WireGuard tunnels with optional double-wrapped **mTLS (TLS 1.3 · X25519MLKEM768)** and automatic safe fallback. |
| **16-Toggle Local Mesh RBAC** | Fine-grained boolean policies per machine (`panes_*`, `files_read/write`, separated anti-exfil `files_upload/download`, `queues`, `messaging`, `dags`, `traces`, `memory`). Mutations stay strictly local unless explicitly unlocked via CLI. |
| **Langfuse-Grade Agent Tracing & Evals** | Auto-detects installed harnesses (`lattice trace enable --auto`) across Claude Code, Codex, OpenCode, AGY, Grok, and Cursor — capturing latency, exact token/cache costs, OTLP export, datasets, and LLM-as-a-Judge evals with 7-day rolloff. |
| **Pure-Rust Embedded Storage · 0 CVEs** | Persists all state in embedded pure-Rust **Fjall LSM** (zero C SQLite, zero external brokers). Every release is SemVer-locked and gated by Grype + `cargo-audit` for zero medium/high/critical CVEs. |

---

## Features

### Terminals & Harnesses
- **Workspaces, Tabs & Split Panes** — arbitrary horizontal/vertical splits with persistent layout state across restarts
- **Multi-Harness Detection** — first-class support for Claude Code, Codex, OpenCode, AGY, Grok, Cursor, Gemini, Aider, Amp, and Goose
- **Cross-Agent Messaging** — durable inbox, reply, ack, and agent discovery across panes and machines
- **File Explorer & Attachments** — browse, preview, drag-drop, paste images/ZIPs, and upload/download with anti-exfiltration policy gates
- **Mobile-First Controls** — Ovis-style bottom sheets, swipe-down dismiss, touch scrollback, and translucent jump-to-bottom button

### Multi-Machine Mesh & Security
- **Tailcat & SSH Transports** — zero-config outbound peer-to-peer tunnels with automatic reconnect and post-upgrade auto-rejoin
- **Double-Wrapped PQC mTLS** — toggleable per node from CLI or Web UI with custom CA/cert upload, live handshake tester, and automatic fallback
- **Device Pairing Gate** — optional 6-digit single-use device enrollment with per-device settings, presence badges, and instant revocation
- **16-Toggle Mesh RBAC** — independent local switches for every surface, with read-only multi-node policy overview in Settings

### Built-In Automation & Storage
- **Multi-Lane Durable Queues** — priorities, leases, retries, dead-letter replay, and fan-out lanes backed by Fjall LSM
- **Encrypted Secret Vault** — write-only secret injection for adapters, webhooks, and flows (secrets are never returned in plaintext)
- **Adapters, Webhooks & Flows** — REST / GraphQL / Protobuf adapters with pagination/mTLS/SSRF guards, HMAC-verified webhooks, and declarative YAML/JSON flows
- **Timed Watches & Loops** — idle-gated reminder watches (`lattice watch`) and event-driven loops with circuit breakers

### Observability, DAGs & Memory
- **Live Per-Pane Task DAGs** — `lattice dag set/start/pass/fail/rework/batch` with interactive pan/zoom graph rendering
- **Traces, Costs & Evals** — per-seat and global full-screen trace explorer, accurate cached-token pricing, OTLP ingest/forwarding, versioned datasets, and judge eval runs
- **Tiered Agent Memory** — hot/cold Fjall memory store with automatic rolloff and scoping

---

## Architecture

Lattice ships as **two synchronized components**:

| Component | Role |
| --- | --- |
| **`lattice`** ([`crates/`](crates/)) | Single static Rust binary containing the CLI, TUI, daemon (`lattice daemon`), Tailcat engine, and embedded host API for remote peers. |
| **Web UI** ([`web/`](web/)) | SvelteKit + Node browser client connecting to the local `lattice` daemon and proxying connected remote machines over Tailcat or SSH. |

---

## Quick Start

### Install

```bash
scripts/install.sh              # builds and installs ~/.local/bin/lattice (requires cargo, go, bun)
sudo scripts/install-host.sh    # installs systemd services: lattice.service + lattice-ui.service (port 3478)
```

Or run the Web UI directly:

```bash
cd web && npm ci && npm run build && npm start   # http://127.0.0.1:3478
```

### Everyday Commands

```bash
lattice                         # open the TUI (auto-starts the daemon)
lattice up                      # resume installed service, or start standalone + print tunnel token
lattice stop                    # shut down all Lattice services on this system (Web UI/host, Tailcat, daemon)
lattice host stop               # stop only the host API (daemon keeps running)
lattice daemon stop             # stop only the daemon
lattice daemon status           # inspect daemon, storage, policies, and transport state
lattice policy list             # view all 16 local Mesh RBAC toggles
lattice trace enable --auto     # auto-wire tracing hooks/OTLP for installed coding harnesses
lattice upgrade                 # self-upgrade CLI + daemon with health check & safe rollback
```

---

## Multi-Machine Mesh

On any remote computer (Linux or macOS), only the `lattice` binary is needed:

```bash
lattice tailcat serve           # starts daemon + host API + Tailcat; prints a tc... address
```

In the Web UI (**Settings → PCs & devices → Add computer**), choose **Tailcat** and paste the address. Peers persist across upgrades and automatically rejoin.

### Ports

| Surface | Default | Override |
| --- | --- | --- |
| Web UI / Host API | `3478` | Web UI: **Settings → Network & ports** · CLI: `lattice tailcat serve --port N` / `LATTICE_WEB_PORT` |
| Remote peer port | `3478` | Web UI: **Add computer** (per machine) · CLI: `--remote-port N` |
| Split mTLS listener | `3479` | Web UI: **Machine Details → mTLS** · CLI: `lattice tls init` |
| OTLP trace ingest | `4318` | Localhost loopback (`http://127.0.0.1:4318/v1/traces`) |
| Tailcat UDP | `3478` | `LATTICE_TAILCAT_UDP_PORT` (`0` = random) |

---

## Security & Policy Controls

- **Local-only policy mutation:** All 15 capability toggles default `ON`; `policy_remote_update` defaults `OFF` and can only be enabled from the local CLI (`lattice policy set policy_remote_update on`).
- **Separated file transfer gates:** `files_read` / `files_write` are decoupled from `files_upload` / `files_download` so you can browse remote trees while blocking data exfiltration.
- **Zero-CVE release gate:** `./scripts/release.sh` scans `Cargo.lock`, `web/package-lock.json`, and the compiled binary with Grype before tagging any release.

---

## Documentation

- CLI reference: `lattice --help`, `lattice tailcat serve --help`, `lattice policy --help`, `lattice trace --help`
- Agent skill manual: `lattice --skill`
- Engineering docs: [`documentation/`](documentation/README.md) · Web client: [`web/`](web/)
