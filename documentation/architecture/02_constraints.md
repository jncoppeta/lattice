# 02. Architecture Constraints

These constraints are **accepted architectural invariants** derived from [design_decisions.pdf](../sources/design_decisions.pdf) and [system_architecture.pdf](../sources/system_architecture.pdf). Future contributors and coding agents must not violate them without an explicitly approved superseding ADR in [`decisions/`](../decisions/).

---

## 2.1 Technical & Operational Constraints

| ID | Constraint | Rationale / Source |
| --- | --- | --- |
| **CON-01** | **Local-first native execution:** Lattice must run as a native local background daemon with a separate TUI client. No mandatory containers, database server, or hosted control plane may be required. | [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md) |
| **CON-02** | **Daemon is authoritative:** The daemon owns execution, persistence, messaging, scheduling, and recovery. Terminal rendering and screen inference are never sources of execution truth. | [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md) |
| **CON-03** | **TUI detachment safety:** Closing, disconnecting, or reopening the TUI client must not interrupt running Agent Bundles or active agent processes. | [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), `AT-02` |
| **CON-04** | **No continuous LLM polling:** Routine monitoring, lifecycle transitions, and stall detection must be deterministic/computational (event-driven + watchdogs). The Coordinator and Orchestrator must not continuously poll transcripts with model inference. | [ADR-0004](../decisions/0004-event-driven-runtime-and-reasoning.md) |
| **CON-05** | **Predefined Agent Bundle selection:** The Orchestrator selects predefined, versioned Agent Bundles from the Registry and receives a run ID; it does not dynamically assemble internal bundle step sequences. | [ADR-0002](../decisions/0002-predefined-versioned-bundles.md) |
| **CON-06** | **Immutable definition pinning per run:** Active Bundle Runs remain pinned to the exact Agent Bundle version active when the run started. Edits produce new versions for subsequent runs only. | [ADR-0002](../decisions/0002-predefined-versioned-bundles.md), `AT-07` |
| **CON-07** | **Durable state recovery (not transcript-only):** Crash recovery must resume from persisted checkpoints, durable mailboxes, and state transitions — never from transcript reconstruction alone. State updates and outbound messages must commit atomically (durable outbox or equivalent). | [ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md) |
| **CON-08** | **Logical seat addressing:** Messaging, transcripts, context, and mailboxes belong to stable logical Seats, not OS process IDs or ephemeral harness instances. | [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md) |
| **CON-09** | **Explicit hooks over screen scraping:** Harness adapters must prefer explicit hooks and structured native events. Terminal screen inference is permitted strictly as a fallback for display status, never for critical state transitions. | [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md) |
| **CON-10** | **Clean degradation when optional modules are disabled:** Disabling semantic memory, remote replication, or remote telemetry export must never break bundle execution, recovery, or local evaluation. Basic transcripts, keyword search, and local traces remain always available. | [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md), `AT-08` |

---

## 2.2 Security & Authority Constraints

| ID | Constraint | Rationale / Source |
| --- | --- | --- |
| **SEC-01** | **Worktrees isolate edits, not security:** Each code-modifying agent gets its own Git worktree, but filesystem, tool, and credential permissions must be enforced separately (with optional sandboxing). | [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md) |
| **SEC-02** | **Escalation policy cannot expand permissions:** Natural-language escalation policies guide Coordinator judgment only; they cannot grant additional runtime permissions beyond what the security layer permits. | [ADR-0004](../decisions/0004-event-driven-runtime-and-reasoning.md), [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md) |
| **SEC-03** | **Evaluator cannot expand its own authority:** The native Evaluation Agent Bundle operates within configured autonomy bounds and must be prevented from modifying its own permission/authority boundaries. | [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md) |
| **SEC-04** | **Opt-in remote data egress & secret hygiene:** Remote model endpoints, backup backends, and telemetry export are strictly opt-in. Secrets must be stored separately from execution records and redacted from exported telemetry/backups. | [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md) |

---

## 2.3 Conventions & Engineering Constraints

| ID | Constraint | Details |
| --- | --- | --- |
| **CONV-01** | **Prototype before promising parity:** Harness adapters, `libghostty` terminal emulation, and third-party reuse boundaries must be validated through prototypes before locking contracts or promising cross-harness feature parity. | `system_architecture.pdf` §6, §7, §13 |
| **CONV-02** | **Distinguish verified facts from unknowns:** Unavailable harness metrics (e.g., token usage or cost) must be recorded as `unknown`, not fabricated. Documentation must explicitly distinguish `accepted` invariants from `proposed` choices and `open` questions. | `system_architecture.pdf` §11; [ADR-0000](../decisions/0000-documentation-framework.md) |
| **CONV-03** | **Project & dependency licensing:** Lattice targets dual `MIT OR Apache-2.0` with a permissive dependency allowlist (no GPL/AGPL copyleft); concrete crate/library versions remain pending Stage 1–2 spikes (`ADR-0008`, `ADR-0018`). | [ADR-0018](../decisions/0018-licensing-and-dependency-policy.md) |
