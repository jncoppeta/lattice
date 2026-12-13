---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §3 §6 §7]
---

# ADR-0003: Logical Seats, Replaceable Agent Instances, and Explicit-Hook Adapters

## Context and Problem Statement

Agent harnesses (Claude Code, Codex, OpenCode, and future tools) have different CLI flags, session models, event hooks, and crash modes. Tying bundle identity, transcripts, and message routing to a single OS process ID or harness-specific session breaks continuity whenever a process crashes or the user swaps harnesses.

## Considered Options

1. **Stable logical Seats owning transcripts, context, and durable mailboxes independently of replaceable Agent Instances, integrated via explicit-hook Harness Adapters over a common local socket API**
2. **Process-bound agents addressed by PID or native harness session ID**
3. **Terminal screen-scraping as the primary lifecycle control channel**

## Decision Outcome

Chosen option: **1. Stable logical Seats + explicit-hook Harness Adapters over a common local socket API**, because it decouples durable Agent Bundle continuity from volatile agent processes and supports interchangeable harnesses (initially **Codex**, then **OpenCode**, with **Claude Code** and future harnesses deferred per [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md)) without making terminal parsing authoritative.

### Consequences

* **Good**, because a Seat can be inspected/reopened after its process exits, and harnesses can be swapped inside a Seat while preserving mailbox continuity and transcript history (`AT-04`).
* **Good**, because explicit native hooks and structured events prevent brittle screen-scraping bugs in critical state transitions (`CON-09`).
* **Bad / Trade-off**, because native session IDs do not transfer across different harnesses; cross-harness restore requires reconstructing context from normalized transcript history, and each adapter must be prototyped before promising parity (`CONV-01`, `OQ-02`).

### Invariants Enforced

* `CON-08`: Messaging, transcripts, context, and mailboxes belong to logical Seat IDs, not PIDs.
* `CON-09`: Prefer explicit hooks/structured events; terminal screen detection is strictly a display-status fallback, never authoritative for critical transitions.
* Adapters normalize launch, input, explicit lifecycle hooks, transcript capture, session IDs, resume, termination, and capability reporting.

## Links & Open Items

* [05. Building Block View](../architecture/05_building_block_view.md)
* [06. Runtime View](../architecture/06_runtime_view.md)
* [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md) (Codex first, then OpenCode; Claude Code deferred)
* Open: `OQ-02` (adapter event coverage & cross-harness transcript normalization), `OQ-04` (local socket API)
