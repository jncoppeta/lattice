# 01. Introduction and Goals

## 1.1 Product Overview

**Lattice** is a local-first, extensible multi-agent bundle framework. Its central separation of responsibility is:

> **The framework owns durable state and deterministic bundle execution; interchangeable agent harnesses supply reasoning.**

Users interact with a persistent **Orchestrator** inside a terminal pane. Rather than repeatedly instructing an orchestrator to assemble individual agents ad hoc, users define, version, and exchange reusable **Agent Bundles** containing a single agent, multiple agents, or nested Agent Bundles. The Orchestrator discovers predefined Agent Bundles from a Registry, delegates tasks, receives concise outcomes and artifact references, and escalates questions to the user only when required.

Lattice runs locally as a native background daemon with a separate attachable/detachable TUI client. No containers, database server, or hosted control plane are required. Remote model inference, asynchronous backups, and telemetry export are explicit, opt-in configuration choices.

---

## 1.2 Requirements Overview

Core functional capabilities (see [03. Context and Scope](./03_context_and_scope.md) for the complete scope boundary):

1. **Predefined, versioned Agent Bundles:** Uniform invocation interface for single-agent, multi-agent, and nested Agent Bundles with explicit step execution contracts.
2. **Durable seats with replaceable harnesses:** Logical seats retain stable identity, transcripts, context, and durable mailboxes independently of the underlying agent process (v1: Codex, OpenCode; extensible to Claude Code and future harnesses).
3. **Deterministic, event-driven runtime:** Durable checkpoints, automatic crash recovery, and computational stall watchdogs without continuous LLM polling.
4. **Two-tier reasoning delegation:** Persistent user-facing Orchestrator paired with a per-run dormant Coordinator governed by natural-language escalation policies.
5. **Detachable terminal UX:** PTY-backed agent panes with independent terminal emulation and reconnectable TUI sessions.
6. **Isolated workspaces & artifacts:** Per-agent Git worktrees for code-modifying steps, shared read-only access for troubleshooting, and durable per-run artifact storage.
7. **Local-first observability & native evaluation:** Always-on local traces and keyword-searchable transcripts, plus a schedulable native evaluation bundle that proposes or applies bounded versioned improvements.
8. **Optional opt-in modules:** Semantic persistent memory, single-writer remote backup/replication (e.g., S3), and OTLP telemetry export — all cleanly disableable without breaking execution or recovery.

---

## 1.3 Quality Goals

Top architectural quality priorities derived from the baseline design (detailed with acceptance scenarios in [10. Quality Requirements](./10_quality_requirements.md)):

| Priority | Quality Goal | Motivation |
| --- | --- | --- |
| **1** | **Durability & Crash Recoverability** | Agent runs are long-lived; disconnecting the TUI or crashing the daemon must not lose acknowledged messages, checkpoints, or active bundle state. |
| **2** | **Determinism & Authoritative Control** | The daemon is the single source of execution truth. Transitions, handoffs, and stall detection are deterministic and computational; LLM judgment is invoked only on meaningful events. |
| **3** | **Local-First Operability** | Must run natively on a developer's machine with zero mandatory hosted services, containers, or external DB servers, and keep functioning when optional modules are disabled. |
| **4** | **Harness Extensibility & Seat Continuity** | Agent harnesses evolve rapidly; separating logical seats from replaceable processes enables swapping harnesses (v1: Codex, OpenCode; extensible to future harnesses) without losing bundle history. |
| **5** | **Safety & Least-Privilege Boundaries** | Git worktrees isolate edits, not security. Runtime permissions remain strictly separate from natural-language escalation policies, and the Evaluator can never expand its own authority. |

---

## 1.4 Stakeholders

| Stakeholder | Role / Expectations |
| --- | --- |
| **End User (Developer / Operator)** | Interacts with the Orchestrator via TUI, inspects seats/panes, answers escalations, creates/exchanges reusable Agent Bundles, and configures local vs. remote services. |
| **Bundle Author** | Defines versioned Agent Bundles (contracts, roles, workspace access, validation, escalation policies) without writing custom daemon orchestration code. |
| **Harness Adapter Maintainer** | Implements and tests integrations for specific agent CLIs/harnesses (v1 priority: Codex, then OpenCode; extensible to Claude Code and future harnesses) against the common local socket API and adapter contract. |
| **Core Maintainers & Future Coding Agents** | Build, extend, and refactor Lattice subsystems while strictly preserving accepted architectural invariants and maintaining this manual. |
