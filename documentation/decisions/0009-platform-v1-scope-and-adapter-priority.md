---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decision Q1/Q3/Q4, design_decisions.pdf, system_architecture.pdf §12-13]
---

# ADR-0009: Platform Support Matrix, v1 Scope Boundary, and Harness Adapter Priority

## Context and Problem Statement

The v0.1 baseline left three critical scoping decisions unresolved:

1. **Operating system support matrix (`OQ-12`):** Whether to target Linux only, Unix-like systems (Linux + macOS), or include Windows from v1.
2. **v1 / MVP delivery boundary (`OQ-13`):** Whether opt-in Stage 7 subsystems (semantic memory, remote backup, OTLP export) belong in v1 or post-v1.
3. **Initial harness adapter priority (`OQ-02`):** Which harness adapters to prototype and build first among Claude Code, Codex, and OpenCode.

## Considered Options

- **Platforms:** Linux only vs. **Linux + macOS (Unix-first)** vs. Linux + macOS + Windows.
- **v1 Scope:** Stages 1–5 vs. **Stages 1–6 (Core + Local Telemetry + Versioning + Native Evaluation)** vs. all Stages 1–7.
- **Harness Priority:** Claude Code first vs. **Codex first, then OpenCode (Claude Code deferred)** vs. all three in parallel.

## Decision Outcome

1. **Platforms (`OQ-12` resolved):** Target **Linux and macOS** (Unix-first: native Unix domain sockets, PTYs, and POSIX permissions). **Windows support is deferred.**
2. **v1 Scope (`OQ-13` resolved):** v1 targets **Stages 1–6**:
   - Stage 1: Daemon, durable local state, local socket API, durable event/outbox model.
   - Stage 2: PTY/terminal emulation, TUI client, and first harness adapter prototype.
   - Stage 3: Logical Seats, crash recovery/reconciliation, and Bundle Registry.
   - Stage 4: Deterministic Execution Engine, Orchestrator, dormant Coordinator, and escalation loop.
   - Stage 5: Workspace isolation (per-coder Git worktrees), security boundaries, and coding bundle example.
   - Stage 6: Local OpenTelemetry traces, bundle versioning/pinning, and native Evaluation Agent Bundle.
   - **Post-v1 (Stage 7):** Optional **Semantic Memory**, **Async Remote Backup (e.g., S3)**, and **External OTLP Export (e.g., Langfuse)**. Core interfaces remain designed for clean opt-in attachment and clean disablement (`CON-10`, `AT-08`).
3. **Harness Adapter Priority (`OQ-02` partial):** Prototype and implement **Codex first**, followed by **OpenCode**. **Claude Code is deferred for now**, while keeping the adapter contract harness-agnostic so Claude Code and other harnesses can be added later without architectural changes.

### Consequences

* **Good**, because Unix-first targeting eliminates Windows IPC/PTY abstraction tax during early prototyping while covering the primary developer environments (Linux and macOS).
* **Good**, because scoping v1 to Stages 1–6 keeps the initial system completely local-first and testable end-to-end against `AT-01`–`AT-09` without blocking on S3, external vector/memory stores, or hosted telemetry backends.
* **Good**, because sequencing Codex -> OpenCode lets us validate cross-harness seat swapping (`AT-04`) across two distinct real harnesses before expanding adapter maintenance surface.
* **Bad / Trade-off**, because Windows users and Claude Code users are not supported in the initial prototype milestones.

### Invariants Enforced

* Core v1 features must not hard-code Codex-only assumptions into the Seat or Runtime layers; the adapter contract must accommodate OpenCode and future harnesses cleanly.
* Stage 7 opt-in modules must remain decoupled behind clean interfaces so v1 runs cleanly without them (`CON-10`, `AT-08`).

## Links & Open Items

* Resolves: `OQ-12`, `OQ-13`
* Updates: [03. Context and Scope](../architecture/03_context_and_scope.md), [07. Deployment View](../architecture/07_deployment_view.md), [ADR-0003](./0003-seats-and-replaceable-harnesses.md)
* Remaining open under `OQ-02`: Concrete normalized transcript schema and capability matrix from Codex & OpenCode prototypes.
