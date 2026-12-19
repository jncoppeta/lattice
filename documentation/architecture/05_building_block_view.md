# 05. Building Block View

This view decomposes Lattice using **C4 Level 2 (Containers)** and **C4 Level 3 (Components)** diagrams, preserving the exact architectural topology defined in [system_architecture.pdf](../sources/system_architecture.pdf) §2.

---

## 5.1 Level 1 — Top-Level System Decomposition (C4 Containers)

```mermaid
flowchart TB
    User["User"]
    TUI["TUI Client<br/>(Rust + Ratatui)"]

    subgraph Daemon["Lattice Daemon (Authoritative Runtime — Rust + Tokio)"]
        Orchestrator["Orchestrator"]
        Registry["Bundle Registry"]
        Engine["Execution Engine"]
        Coordinator["Coordinator<br/>(Per-Run, Dormant)"]
        Seats["Seat Manager &<br/>Durable Mailboxes"]
        PTY["PTY & Terminal Emulation<br/>(Accepted v1: alacritty_terminal + portable-pty)"]
        Memory["Memory Subsystem<br/>(Always-on Keyword +<br/>Opt-In Semantic)"]
        Telemetry["Telemetry Subsystem<br/>(Local OTel + Opt-In OTLP)"]
        Evaluation["Evaluation Subsystem<br/>(Native Agent Bundle + Scheduler)"]
    end

    SQLite[("Durable State Store<br/>(SQLite WAL + FTS5)")]
    Artifacts[("Filesystem Artifact Store<br/>(Plans, Logs, Patches)")]
    Backup["Async Backup Worker<br/>(Opt-In, e.g., S3)"]
    Adapters["Harness Adapters<br/>(v1: Codex, OpenCode;<br/>Deferred: Claude Code & Future)"]

    User --> TUI
    TUI <-->|"Local Socket API"| Daemon
    Orchestrator --> Registry
    Orchestrator --> Engine
    Engine --> Coordinator
    Engine --> Seats
    Engine --> SQLite
    Engine --> Artifacts
    Seats --> PTY
    Seats <-->|"Local Socket API + Hooks"| Adapters
    PTY <--> Adapters
    Daemon --> Orchestrator
    Daemon --> Memory
    Daemon --> Telemetry
    Daemon --> Evaluation
    SQLite -.->|"Snapshots &<br/>Incremental Sync"| Backup
    Artifacts -.->|"Referenced<br/>Artifacts"| Backup
```

> **Authoritative Boundary (`CON-02`):** The Daemon owns execution truth. Terminal rendering (`TUI` + `PTY`) and screen inference are strictly observational and never drive critical state transitions.

---

## 5.2 Level 2 — Core Building Blocks & Responsibilities

### A. User Interface Layer

| Building Block | Responsibility | Key Interfaces |
| --- | --- | --- |
| **TUI Client** | Separate attachable/detachable terminal client rendering panes: Orchestrator, active/historical Seats, **live Bundle Graph visualization** (step nodes, edges, parallel branches, cycle counters, nested run drill-down per [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)), status indicators, artifact links, and pending approvals. | Connects to Daemon over local socket API; stateless with respect to execution truth. |
| **Web Bridge** *(optional)* | Loopback HTTP/WebSocket process (`lattice-web`) that lets a browser list runs, answer escalations, and attach to a seat. A remote computer is an SSH local forward to that process. | Same-UID client of `control.sock` (`auth.hello` role `tui`) and `pty.sock`. Browsers never see the sockets or `control.token` ([ADR-0021](../decisions/0021-optional-web-bridge.md)). |

### B. Authoritative Daemon — Core Execution

| Building Block | Responsibility | Key Interfaces |
| --- | --- | --- |
| **Orchestrator** | Primary persistent conversational interface with the user. Discovers Agent Bundles via the Registry, delegates tasks, receives concise outcomes + artifact references, optionally retrieves relevant memories before delegation, and escalates questions to the user when needed. | Reads `Registry`, starts runs via `Engine`, communicates via `Seats`/mailboxes, queries optional `Memory`. |
| **Bundle Registry** | Catalog of versioned Agent Bundles, discovery descriptions, invocation criteria, and configurable defaults. Supports immutable version pinning and rollback lookup. | Queried by `Orchestrator` and `Engine`; backed by `Durable State Store`. |
| **Execution Engine (Runtime)** | Deterministic, event-driven state machine managing Bundle Runs, step contracts, handoff validation (deterministic or explicit reasoning step), transitions, retries/loops, version pinning, atomic checkpoints, durable outbox commits, crash reconciliation, and computational stall watchdogs. | Coordinates `Coordinator`, `Seats`, `Workspace Manager`, `Durable State Store`, and `Artifact Store`. |
| **Coordinator** | Per-run reasoning authority that stays dormant until a meaningful runtime event (e.g., clarification request, failure needing judgment, policy boundary) wakes it. Evaluates events using natural-language escalation policy and either replies to the blocked seat or escalates to the Orchestrator. Cannot expand runtime permissions (`SEC-02`). | Event-triggered by `Engine`; sends responses/escalations through durable mailboxes. |
| **Seat Manager & Mailboxes** | Manages logical **Seats** — stable addresses owning persisted transcripts, normalized context, and durable mailboxes (persist-before-delivery, ack, deduplication). Decouples bundle identity from ephemeral **Agent Instances** and supports reopening exited seats or swapping harnesses. | Invoked by `Engine`; drives `PTY` and communicates with `Harness Adapters` over the local socket API. |
| **PTY & Terminal Emulation** | Spawns and tracks PTYs for active agent processes while maintaining independent terminal screen state (`alacritty_terminal` + `portable-pty` behind `TerminalEmulator` per [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md)) streamed to the TUI client over `pty.sock`. Separates raw terminal output from structured transcripts and runtime events. | Controlled by `Seat Manager`; serves screen state to `TUI Client`. |
| **Workspace & Security Manager** | Provisions per-step workspace access declared in Agent Bundles: isolated Git worktree per code-modifying agent, shared read-only sources for troubleshooting, per-run artifact directories, and independent filesystem/tool/credential permission enforcement (plus optional sandboxing). | Called by `Engine` before step start and during commit/patch handoff & integration. |

### C. Harness Integration Layer

| Building Block | Responsibility | Key Interfaces |
| --- | --- | --- |
| **Local Socket API** | Shared local IPC contract (`control.sock` JSON-RPC 2.0 NDJSON + `pty.sock` 16-byte big-endian binary frames, [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)) used by the TUI client, daemon runtime, and harness adapters. Addresses logical Seat IDs, not process IDs. | Peer UID check + `auth.hello` (`control.token` vs. Seat-scoped `seat_token`). |
| **Harness Adapters** (`Codex` first, `OpenCode` second; `Claude Code` & future deferred) | Harness-specific shims normalizing launch, input delivery, explicit lifecycle hooks/events, streaming transcript capture, native session IDs, resume, termination, and capability reporting. Screen detection is fallback for display status only (`CON-09`, [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)). | Connects to `Local Socket API` and manages harness CLI process inside `PTY`. |

### D. Persistence & Opt-In Subsystems

| Building Block | Responsibility | Required / Optional |
| --- | --- | --- |
| **Durable State Store** (Proposed: SQLite) | Authoritative transactional store for Agent Bundles & versions, runs, steps, seats, messages/outbox, transcripts, checkpoints, trace indexes, and pending approvals. | **Required (Core)** |
| **Filesystem Artifact Store** | Durable per-run storage for large outputs (plans, logs, patches, test results) referenced by database records. | **Required (Core)** |
| **Basic Transcript & Keyword Search** | Streaming transcript capture and keyword retrieval over persisted transcripts. | **Required (Core)** |
| **Telemetry Subsystem** | OpenTelemetry-compatible local trace/event persistence tagged by bundle/version/run/seat/agent/correlation ID; optional OTLP export (e.g., Langfuse) with secret redaction. | **Local: v1 Core; OTLP Export: Post-v1 Opt-In** |
| **Evaluation Subsystem** | Native Lattice Agent Bundle + user-configurable scheduler that inspects local traces, transcripts, and outcomes to recommend, request approval for, or auto-apply permitted improvements as new versions with rollback. | **v1 Core** |
| **Semantic Memory Subsystem** | Optional system-wide episodic/semantic/procedural memory behind a common interface, with hybrid retrieval/reranking and a background consolidation bundle with provenance. Derived knowledge only. | **Post-v1 Opt-In** |
| **Async Backup / Replication Worker** | Optional single-writer asynchronous backup (e.g., S3) shipping consistent snapshots, incremental changes, referenced artifacts, and recovery metadata with retry, encryption, integrity checks, and versioning. | **Post-v1 Opt-In** |

---

## 5.3 Level 3 — Rust Cargo Workspace Crate Map (C4 Code Level)

Following graduation of [ADR-0008](../decisions/0008-proposed-implementation-stack.md) and [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md), Lattice is structured as a multi-crate Cargo workspace under [`crates/`](../../Cargo.toml):

| Workspace Crate | Kind | Responsibility | Maps To Building Block(s) |
| --- | --- | --- | --- |
| **`crates/lattice-core`** | Library | Canonical domain types (`BundleRunStatus`, `StepStatus`, `DurableMessage`, `Part`, `ArtifactRef`, `FidelityTier`), Stage 1 + Stage 2 YAML 1.2 + JSON Schema Draft 2020-12 validators (`agent-bundle`, `global-config`, `evaluation-policy`, `socket-message`), and the internal `TerminalEmulator` trait (`ADR-0019`). | Domain Model, Registry Validation, Terminal Abstraction |
| **`crates/lattice-storage`** | Library | Bundled SQLite WAL (`synchronous=FULL`) + FTS5 persistence (`storage.v1.sqlite.sql`), forward-only migration runner with `VACUUM INTO` pre-migration backups, atomic checkpoint/outbox/cycle-counter commits, SHA-256 `seat_token` verification, escalation/approval & local OTel trace tables, and atomic write-then-rename Artifact Store (`ADR-0014`). | Durable State Store, Filesystem Artifact Store, Keyword Search |
| **`crates/lattice-ipc`** | Library | JSON-RPC 2.0 NDJSON client/server framing over `control.sock`, cross-platform Linux/macOS OS peer UID check (`SO_PEERCRED`/`getpeereid`), role/seat-scoped auth handshake, and 16-byte big-endian `pty.sock` binary frame codec (`ADR-0013`). | Local Socket API |
| **`crates/lattice-pty`** | Library | Pure-Rust `AlacrittyEmulator` (`alacritty_terminal`), POSIX PTY lifecycle manager (`portable-pty`) with mandatory `LATTICE_CONTROL_TOKEN` scrubbing (`SEC-04`), virtual screen buffers for structured-stream adapters, and the `pty.sock` binary frame server (`AT-02`, `ADR-0019`). | PTY & Terminal Emulation |
| **`crates/lattice-adapters`** | Library | Built-in first-party `codex`, `opencode`, and offline `mock` harness adapters (implementing Spike C token-delta and session-export reconciliation quirks), `ActivityTracker` real-time per-tool-call telemetry, `LATTICE_ORCHESTRATOR_SKILL` (Herdr-style operating manual), Git worktree metadata inspection, and Draft 2020-12 `SwapHandoffPacket` builder (`ADR-0015`, `AT-04`). | Harness Adapters |
| **`crates/lattice-runtime`** | Library | Deterministic Execution Engine (`agent`, `bundle`, `parallel` steps, template interpolation, handoff validation, runtime-enforced cycle guards), persistent coding-harness-backed `OrchestratorSeat` (`orchestrator:main` running `codex`/`opencode` with `LATTICE_ENV=1` and auto-bootstrap), Git worktree manager (`AT-05`), dormant per-run Coordinator & escalation resumption (`AT-06`), cross-harness Seat swap orchestration (`AT-04`), local OTel span emission, and native Evaluation + `SEC-03` guardrail diff verifier (`AT-09`). | Execution Engine, Coordinator, Orchestrator, Workspace Manager, Telemetry, Evaluation |
| **`crates/latticed`** | Binary | Authoritative local background daemon initializing `0700`/`0600` runtime/data dirs, auto-bootstrapping the default coding-harness Orchestrator Seat, serving `control.sock` + `pty.sock`, managing Bundle Registry, Bundle Runs, Seats, escalations/approvals, traces, evaluations, and crash recovery (`AT-03`). | Lattice Daemon |
| **`crates/lattice`** | Binary | Detachable CLI (`lattice --skill`, `orchestrator`, `bundle`, `run`, `seat`, `escalation`, `eval`) and 5-tab interactive Ratatui TUI (`Orchestrator` live native `codex`/`opencode` PTY, `Graph` sub-tabbed by runs with clickable 2D nodes -> live agent panes & per-tool icons `AT-10`, `Catalog` with in-TUI rename, `Escalations` & traces, `Settings` with live themes) plus arrow/mouse navigation and clean detach `AT-02`. | TUI / CLI Client |
| **`crates/lattice-web`** | Binary | Optional loopback HTTP/WebSocket bridge. Speaks `control.sock` and `pty.sock` as the same user as `latticed` and proxies a remote bridge over an SSH local forward ([ADR-0021](../decisions/0021-optional-web-bridge.md)). | Web Bridge |
| **`crates/lattice` (all-in-one host)** | Binary | Embeds the compiled host API (`web/server.mjs`) and runs `latticed` in-process (`lattice daemon start`), so `lattice tailcat serve` / `lattice host start` make a CLI-only computer reachable from a remote Web UI on `127.0.0.1:3478` ([ADR-0022](../decisions/0022-all-in-one-cli-host.md)). | Web Bridge |

*Historical validation prototypes remain isolated outside workspace members under `spikes/`.*
