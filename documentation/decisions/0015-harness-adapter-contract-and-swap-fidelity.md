---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-02, design_decisions.pdf, system_architecture.pdf §6-7 §13]
---

# ADR-0015: Dual-Mode Harness Adapter Contract, Cross-Harness Swap Fidelity, and Plugin Packaging

## Context and Problem Statement

Lattice decouples persistent **Seats** from replaceable **Agent Instances** (`ADR-0003`) so users can run interchangeable harnesses (v1 priority: **Codex** first, then **OpenCode**; Claude Code deferred per `ADR-0009`) and swap harnesses mid-run (`AT-04`). Finalizing `reference/adapter-contract.md` (`OQ-02`) required deciding:

1. Whether adapters execute harnesses in interactive PTY mode, structured headless stream mode, or both.
2. How Seat context is reconstructed and documented when swapping across incompatible harnesses where native session IDs do not transfer.
3. How first-party adapters and future/custom external harnesses plug into the daemon.

## Considered Options

- **Execution Mode:** **Dual-mode (default Interactive PTY + Native Hooks/Event Sidecar, plus Structured Headless Stream for deterministic non-interactive steps)** vs. interactive PTY only vs. headless API/JSONL only.
- **Swap Reconstruction (`AT-04`):** **Structured handoff packet (active step contract + bounded normalized transcript turns + pending mailbox/artifact refs + worktree status) tagged with explicit fidelity tier (`native_resume` | `reconstructed_history` | `summary_only`)** vs. full verbatim transcript replay vs. mandatory LLM summarization.
- **Packaging:** **Built-in first-party adapters (Codex, OpenCode) + out-of-process external adapter plugin contract over `control.sock` JSON-RPC 2.0** vs. out-of-process only vs. compiled-only.

## Decision Outcome

1. **Dual-Mode Adapter Contract:**
   - Default execution mode is **`interactive_pty`**: runs the harness interactively inside a managed PTY (`system_architecture.pdf` §7) while capturing authoritative lifecycle transitions and streaming transcripts via explicit native hooks, plugins, or local session/event sidecars (`CON-09`).
   - Optional **`structured_stream`** mode runs non-interactive structured invocations (e.g., `codex exec --json`, `opencode run --format json`) for deterministic steps where an interactive harness TUI is unnecessary, still exposing readable output in the Seat pane and emitting identical normalized events.
2. **Structured Cross-Harness Swap Handoff & Explicit Fidelity Tiers (`AT-04`):**
   - Same-harness resume uses native session IDs when supported (`fidelity_tier: native_resume`).
   - Cross-harness swaps (`codex` <-> `opencode`) construct a deterministic **Swap Handoff Packet** containing: (a) active step contract & inputs, (b) bounded recent normalized transcript turns from `transcript_entries`, (c) pending durable mailbox messages and artifact references, and (d) current Git worktree state (branch, `HEAD`, dirty status/diff ref), tagged with `fidelity_tier: reconstructed_history` (or `summary_only` if heavily truncated). No mandatory LLM call is required to swap (`CON-04`).
3. **Built-In + External Plugin Packaging:**
   - First-party **Codex** and **OpenCode** adapters ship built-in with Lattice.
   - Future and custom harnesses plug in as standalone external adapter executables authenticating over `control.sock` (`role: adapter`, Seat-scoped ephemeral `seat_token` per `ADR-0013`) using the exact same JSON-RPC 2.0 `adapter.*` and `mailbox.*` methods — no daemon recompilation required.

> **Prototype Gate (`CONV-01`):** Per `system_architecture.pdf` §6, capability matrices for Codex and OpenCode must be verified through live Stage 2 prototypes before claiming feature parity.

### Consequences

* **Good**, because users get live interactive harness PTY panes by default while deterministic steps can opt into clean structured JSONL streams without changing the Runtime or Bundle schema.
* **Good**, because cross-harness swaps degrade transparently with an explicit, recorded `fidelity_tier` and zero hidden context loss (`AT-04`).
* **Good**, because third-party harnesses (or Claude Code later) can be added out-of-process against a frozen wire contract.
* **Bad / Trade-off**, because built-in adapters must maintain explicit capability flags distinguishing what works in `interactive_pty` vs. `structured_stream` mode.

### Invariants Enforced

* Terminal screen detection remains strictly non-authoritative display status (`adapter.display_status`) and must never drive Execution Engine transitions (`CON-09`).
* Every adapter must call `adapter.register_capabilities` on startup; unsupported features must be declared `false`/`unknown` rather than faked (`CONV-01`, `CONV-02`).
* Every cross-harness Seat swap records its exact `fidelity_tier` and handoff metadata in the Seat's transcript and trace span (`AT-04`).

## Links & Open Items

* Partially resolves `OQ-02` (contract & schemas locked; live Codex & OpenCode hook/event parity verification pending Stage 2 prototypes per `CONV-01`).
* Implemented by: [`reference/adapter-contract.md`](../reference/adapter-contract.md), [`reference/schemas/adapter-contract.v1.schema.json`](../reference/schemas/adapter-contract.v1.schema.json)
* Related: [ADR-0003](./0003-seats-and-replaceable-harnesses.md), [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md), [ADR-0013](./0013-local-socket-protocol-and-auth.md), [ADR-0014](./0014-durable-storage-and-artifact-layout.md)
