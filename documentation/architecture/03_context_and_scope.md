# 03. Context and Scope

This section defines Lattice's formal **scope assessment** (what is in scope, optional, proposed, and deferred/out of scope) and its external business and technical context.

---

## 3.1 Scope Assessment

Derived from [design_decisions.pdf](../sources/design_decisions.pdf) and [system_architecture.pdf](../sources/system_architecture.pdf) (Draft v0.1).

### A. In Scope — v1 Core System (Accepted — Stages 1–6)

Per [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), v1 targets **Linux and macOS** (Unix-first; Windows deferred) and delivers Stages 1–6 to satisfy the acceptance scenarios (`AT-01`–`AT-10` in [10. Quality Requirements](./10_quality_requirements.md)):

| Area | In-Scope Capabilities |
| --- | --- |
| **Daemon & TUI Architecture** | Native local background daemon owning execution, persistence, messaging, scheduling, and recovery; separate attachable/detachable TUI client communicating over a local socket API on Linux and macOS. |
| **Bundle Registry & Definitions** | Discoverable, invocable, versioned Agent Bundles authored in **YAML backed by a strict JSON Schema** ([ADR-0010](../decisions/0010-agent-bundle-format.md)), supporting single-agent, multi-agent, and nested Agent Bundles through one uniform invocation interface. Global and per-bundle configuration. |
| **Deterministic Execution Engine** | Step execution contracts (inputs, outputs, handoff/completion criteria, deterministic or reasoning validation, transitions, retry/loop rules, workspace access, failure behavior, escalation policy). Atomic transition/artifact persistence; run-pinned definition versions. |
| **Seats & Replaceable Agent Instances** | Logical Seat abstraction owning stable address, durable transcript, context, and durable mailbox independently of agent processes. Reopenable seats after process exit; harness swapping with documented context fidelity. |
| **Orchestrator & Coordinator** | Persistent user-facing Orchestrator pane (selects Agent Bundles, delegates, receives concise outcomes & escalations, asks user when needed) + per-run dormant Coordinator (event-triggered judgment within natural-language escalation policy). Computational stall/failure watchdogs; zero continuous LLM polling. |
| **Local Socket API & Durable Messaging** | Shared local socket API for TUI, runtime, and adapters addressing logical seats. Persist-before-delivery durable mailboxes, acknowledgements, retry deduplication, and core message types (`delegation`, `progress`, `completion`, `failure`, `clarification`, `response`, `escalation`, `cancellation`). |
| **Harness Adapters** | Extensible adapter interface normalizing launch, input, explicit lifecycle hooks/events, transcript capture, session IDs, resume, termination, and capability reporting. **v1 priority ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)): Codex first, then OpenCode** (Claude Code deferred for now). |
| **Terminal & PTY UX** | PTY execution per active agent, independent terminal screen state, pane rendering, **live TUI Bundle Graph visualization** (step state machine, parallel branches, cycle counts, nested drill-down per [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)), status indicators, artifact links, pending approvals, reconnectable sessions, and separation of raw terminal output from structured transcripts/events. |
| **Durable State & Crash Recovery** | Local persistent DB (definitions/versions, runs, steps, seats, messages, transcripts, checkpoints, trace indexes, pending approvals) + filesystem artifact store. Atomic state + outbound event commits (outbox), streaming transcript persistence, restart reconciliation, and idempotency/reconciliation for external side effects. |
| **Workspace Isolation & Security** | Configurable workspace access per Agent Bundle: isolated Git worktree per code-modifying agent with explicit commit/patch handoff & conflict handling; shared read-only sources for investigation; per-run durable artifact store; separate filesystem/tool/credential permissions and secret separation/redaction. |
| **Always-On Basic Transcripts & Local Telemetry** | Persistent transcripts with keyword retrieval; OpenTelemetry-compatible local traces/events tagged by Agent Bundle/version, run, seat, agent, and correlation ID (recording available latency, tokens, cost, outcomes, errors; leaving unavailable metrics `unknown`). |
| **Native Evaluation Bundle** | Schedulable native Agent Bundle using Lattice's own execution primitives to inspect transcripts/traces/outcomes and recommend, request approval for, or automatically apply permitted improvements after validation — publishing new versions with rollback and unable to expand its own authority. |

### B. In Scope — Post-v1 Optional Opt-In Modules (Accepted Architecture, Stage 7)

Per [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), Stage 7 optional modules (Semantic Memory, Async Remote Backup, and OTLP Export) are **post-v1**, while optional sandboxing and opt-in remote model endpoints remain configurable options. Core execution, crash recovery, and local evaluation **must work cleanly when all optional modules are disabled** (`CON-10`, `AT-08`):

| Module | In-Scope Capabilities |
| --- | --- |
| **System-Wide Semantic Memory** | Optional semantic memory storing episodic events, semantic facts, and procedural lessons behind a common memory interface. Background consolidation bundle with provenance; configurable local or remote embedding, reranking, and extraction models. Derived knowledge only (non-authoritative). |
| **Asynchronous Remote Replication / Backup** | Optional remote backend (e.g., S3) replicating consistent snapshots + incremental updates asynchronously with retry, encryption, integrity checks, versioning, artifacts, and recovery metadata. Single-writer cross-device restore/resume. |
| **Optional OTLP Telemetry Export** | Opt-in export of OpenTelemetry traces/events to compatible backends (e.g., Langfuse). |
| **Optional Sandboxing & Remote Model Endpoints** | Opt-in process/filesystem sandboxing beyond permission checks; opt-in remote LLM endpoints alongside local models. |

### C. Proposed — Subject to Prototype Validation Before Locking

Confirmed in [ADR-0008](../decisions/0008-proposed-implementation-stack.md): the **entire implementation stack remains `proposed`** until initial technical spikes validate every component (including `libghostty`). Also tracked in [11. Risks and Technical Debt](./11_risks_and_technical_debt.md):

- **Implementation stack (all `proposed` pending spikes):** Rust daemon, Ratatui TUI client, `libghostty` terminal emulation + PTYs, SQLite durable state, Unix domain sockets.
- **Protocol / library candidates:** A2A-inspired structured task/artifact semantics; hybrid keyword + vector retrieval + reranking (`Mem0` candidate, not commitment).
- **Architectural references (not dependencies):** Herdr (daemon/architecture reference), OpenRig (seat addressing & continuity inspiration), Treehouse (worktree reference).
- **Proposed bundle lifecycle & evaluation safeguards:** State machine (`queued -> running -> waiting for input or review -> running -> completed | failed | cancelled`) and baseline comparisons / regression tests.

### D. Explicitly Deferred or Out of Scope

| Item | Classification | Notes |
| --- | --- | --- |
| **Windows OS support** | **Deferred** | v1 targets Linux + macOS Unix-first ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)). |
| **Claude Code harness adapter** | **Deferred (initial phase)** | v1 prototypes Codex first, then OpenCode; adapter contract stays extensible for Claude Code later ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)). |
| **Stage 7 opt-in modules** (Semantic Memory, S3 Backup, OTLP Export) | **Post-v1** | Accepted in architecture; deferred past v1 (Stages 1–6) while keeping interfaces cleanly pluggable ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)). |
| **Resource governance enforcement** (budgets, cost caps, concurrency limits, execution timeouts) | **Deferred** | Basic stall watchdogs and failure detection remain in scope. |
| **Simultaneous multi-device editing / multi-writer sync** | **Deferred** | Replication initially supports single-writer restore/resume on another machine only. |
| **RPO / RTO numerical targets** | **Deferred** | To be defined after storage/backup format is finalized. |
| **Advanced telemetry dashboards & bespoke integrations** | **Low Priority / Deferred** | Local traces + standard OTLP export are the baseline. |
| **Mandatory containers, DB servers, or hosted control planes** | **Out of Scope** | Violates `CON-01` (local-first). |
| **Dynamic bundle step assembly by Orchestrator** | **Out of Scope** | Violates `CON-05` (predefined Agent Bundle selection). |
| **Continuous LLM polling / screen inference as execution truth** | **Out of Scope** | Violates `CON-02`, `CON-04`, `CON-09`. |

---

## 3.2 Business Context (C4 Level 1 — System Context)

```mermaid
flowchart TB
    User["User (Developer / Operator)"]

    subgraph Lattice["Lattice (Local-First Agent Bundle System)"]
        Core["Lattice Daemon + TUI Client"]
    end

    Harnesses["Agent Harnesses<br/>(v1: Codex, OpenCode;<br/>Deferred: Claude Code & Future)"]
    GitRepo["Local Git Repositories &<br/>Filesystem Workspaces"]
    Models["Model Endpoints<br/>(Local or Opt-In Remote LLMs /<br/>Embeddings / Rerankers)"]
    Backup["Opt-In Remote Backup<br/>(e.g., S3)"]
    Telemetry["Opt-In OTLP Backend<br/>(e.g., Langfuse)"]

    User <-->|"Terminal panes, requests,<br/>escalations, approvals"| Core
    Core <-->|"PTY + local socket API +<br/>explicit hooks/events"| Harnesses
    Core <-->|"Git worktrees, shared read-only<br/>sources, artifact store"| GitRepo
    Core -->|"Opt-in inference &<br/>memory model calls"| Models
    Harnesses -->|"Agent reasoning &<br/>model calls"| Models
    Core -.->|"Async encrypted snapshots &<br/>incremental backup (opt-in)"| Backup
    Core -.->|"OTLP trace/event export<br/>(opt-in)"| Telemetry
```

---

## 3.3 Technical Context & External Interfaces

| External Actor / System | Interface / Protocol | Direction | Authority / Guarantees |
| --- | --- | --- | --- |
| **User** | Native TUI client attached via local socket to daemon | Bidirectional | Interactive; disconnecting TUI does not stop daemon work. |
| **Agent Harnesses** (v1: Codex, OpenCode; deferred: Claude Code, future) | PTY I/O + Harness Adapter over local socket API (explicit lifecycle hooks/events preferred; screen status fallback only) | Bidirectional | Harnesses supply reasoning; daemon owns seats, state, and transitions. |
| **Local Git & Filesystem** | Git worktree commands/libraries + local artifact directory + permission enforcement | Read / Write (per Agent Bundle policy) | Each code-modifying agent gets an isolated worktree; read-only steps may share sources. |
| **Model Endpoints** | Local or opt-in remote inference APIs (Orchestrator, Coordinator, validation/evaluation steps, optional memory models) | Outbound | Explicit global/bundle configuration; secrets isolated. |
| **Remote Backup Backend** (opt-in) | Asynchronous S3-compatible (or configured) object storage | Outbound (restore: Inbound) | Local state remains authoritative; single-writer restore/resume. |
| **Telemetry Backend** (opt-in) | OpenTelemetry Protocol (OTLP) export (e.g., Langfuse) | Outbound | Local traces remain primary; secrets redacted prior to export. |
