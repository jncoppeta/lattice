# 04. Solution Strategy

This section summarizes the foundational architectural strategy and the proposed technology choices that realize Lattice's quality goals ([01. Introduction and Goals](./01_introduction_and_goals.md)).

---

## 4.1 Core Architectural Patterns

| Goal / Problem | Architectural Strategy | Status |
| --- | --- | --- |
| **Local-first durability without external infra** | Split into an authoritative background **daemon** and a stateless, reconnectable **TUI client** communicating over a local socket API. Store structured state in an embedded relational database and large outputs in a local filesystem artifact store. | **Accepted** ([ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), [ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md)) |
| **Harness interchangeability & crash continuity** | Introduce **Seats** as stable logical identities (address, transcript, context, durable mailbox) decoupled from ephemeral **Agent Instances** (harness processes). Swapping harnesses preserves seat history and mailbox continuity. | **Accepted** ([ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md)) |
| **Predictable execution without runaway LLM costs** | Separate deterministic control flow (**Runtime** + **Agent Bundle Contracts** + computational watchdogs) from event-triggered judgment (**Coordinator** dormant until meaningful events; **Orchestrator** handles user conversation and escalation). | **Accepted** ([ADR-0002](../decisions/0002-predefined-versioned-bundles.md), [ADR-0004](../decisions/0004-event-driven-runtime-and-reasoning.md)) |
| **Atomic recovery across process crashes** | Persist transcripts as updates arrive, checkpoint every Agent Bundle transition, and commit state mutations together with outbound messages using a **durable outbox** pattern. Reconcile live processes and side effects explicitly on restart. | **Accepted** ([ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md)) |
| **Safe concurrent code modification** | Assign each code-modifying agent an isolated **Git worktree** with explicit commit/patch handoff, while enforcing filesystem/tool/credential permissions independently of Git isolation and natural-language policies. | **Accepted** ([ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md)) |
| **Composable self-improvement without runaway autonomy** | Implement **Evaluation** as a native Lattice Agent Bundle consuming local traces and transcripts, producing new bundle versions with rollback, bounded by an explicit evaluation policy and hard authority boundaries. | **Accepted** ([ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md)) |
| **Graceful feature modularity** | Keep semantic memory, remote backup, and OTLP export behind clean interfaces as strictly opt-in modules so disabling them cannot impair execution or recovery. | **Accepted** ([ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md)) |

---

## 4.2 Validated v1 Technology Stack ([ADR-0008](../decisions/0008-proposed-implementation-stack.md) — Accepted)

Validated empirically via Spikes A, B, and C (all active dependencies 100% `ADR-0018`-compliant):

| Concern | Accepted v1 Choice | Status / Evidence |
| --- | --- | --- |
| **Daemon runtime & Unix IPC** | Rust (Edition 2024) + `tokio 1.54.1` (`UnixListener`, `SO_PEERCRED`/`getpeereid`) | **Accepted** (Spike B: 12 µs ping) |
| **TUI client** | Rust + `ratatui 0.30.2` | **Accepted** ([ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md), Spike A: 122 µs frames) |
| **Terminal emulation & PTYs** | `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` behind `TerminalEmulator` trait (`libghostty-vt` optional later) | **Accepted** ([ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md), Spike A: 14/14 fidelity, 45.6 MiB/s) |
| **Durable local database** | Bundled SQLite (`rusqlite 0.44.0`, WAL + `synchronous=FULL` + FTS5 + `VACUUM INTO`) | **Accepted** ([ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md), Spike B: 243 fsync tx/sec) |
| **YAML 1.2 + JSON Schema** | `serde-saphyr 3.0.0` (`strict_booleans=true`) + `jsonschema 0.65.0` (`default-features=false`) | **Accepted** ([ADR-0010](../decisions/0010-agent-bundle-format.md), Spike B verified) |
| **Structured messaging** | JSON-RPC 2.0 NDJSON (`control.sock`) aligned with A2A `Part`/`Artifact` + binary `pty.sock` | **Accepted** ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md), Spike B verified) |
| **Optional semantic memory (Post-v1)** | Hybrid keyword + vector search + metadata filtering + reranking (`Mem0` candidate) | **Proposed (Stage 7)** (`OQ-10`) |
| **Architectural references** | Herdr (reference), OpenRig (seat addressing/continuity inspiration), Treehouse (worktree reference) | Reference only — not runtime dependencies |

---

## 4.3 Agreed v1 vs. Post-v1 Build Phasing

Per [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), **v1 targets Stages 1–6** on Linux and macOS (starting with **Codex**, then **OpenCode**), while **Stage 7 is scheduled post-v1**:

### v1 Target (Stages 1–6)
1. **Foundation:** Daemon process, local durable store, local socket API, and durable event/outbox model.
2. **Terminal & First Adapter:** PTY management, terminal emulation spike, TUI client, and **Codex** adapter prototype.
3. **Continuity & Discovery:** Seats, durable mailboxes, crash recovery/reconciliation, **OpenCode** adapter (validating `AT-04`), and YAML + JSON Schema Bundle Registry ([ADR-0010](../decisions/0010-agent-bundle-format.md)).
4. **Orchestration Core:** Deterministic Execution Engine, Orchestrator, dormant Coordinator, and escalation loop.
5. **Workspaces & Reference Agent Bundle:** Git worktree isolation, artifact storage, security boundaries, and the planner/coder/reviewer coding bundle.
6. **Observability & Self-Improvement:** Local OpenTelemetry traces, bundle versioning/pinning, and native Evaluation Agent Bundle.

### Post-v1 Target (Stage 7)
7. **Opt-In Extensions:** Optional semantic memory, asynchronous remote replication (e.g., S3), external OTLP integrations (e.g., Langfuse), and additional harness adapters (e.g., Claude Code).
