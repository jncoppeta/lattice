# Lattice System Manual

**Status:** v1 MVP Implemented (Rust Cargo Workspace + Verified `AT-01`–`AT-10`)  
**Last Updated:** 2026-12-10  
**Source Baseline:** [design_decisions.pdf](./sources/design_decisions.pdf), [system_architecture.pdf](./sources/system_architecture.pdf) *(frozen v0.1 PDFs using the legacy term "workflow", canonically renamed to **Agent Bundle** in [ADR-0011](./decisions/0011-rename-workflow-to-agent-bundle.md))*

This directory is the canonical engineering manual for **Lattice** — a local-first, extensible multi-agent bundle framework. It is structured so human engineers and future coding agents can understand system invariants, inspect accepted vs. proposed decisions, and safely extend or modify Lattice over time.

---

## Documentation Framework

Lattice uses a **Docs-as-Code** stack combining four complementary industry standards (see [ADR-0000](./decisions/0000-documentation-framework.md)):

| Layer | Standard | Directory | Purpose |
| --- | --- | --- | --- |
| **System Blueprint** | **arc42** (12 sections) | [`architecture/`](./architecture/) | Goals, constraints, scope, building blocks, runtime behavior, deployment, crosscutting invariants, quality scenarios, risks, and glossary. |
| **Visual Diagrams** | **C4 Model** (in Mermaid) | Embedded in `architecture/` | Version-controlled, text-diffable Context, Container, Component, and Runtime diagrams readable by both humans and AI agents. |
| **Decision Log** | **MADR 4.0** (YAML frontmatter) | [`decisions/`](./decisions/) | Immutable architectural decision records explicitly separating `accepted` invariants from `proposed` choices. |
| **Operational Manual** | **Diátaxis** (`reference/` & `guides/`) | [`reference/`](./reference/), [`guides/`](./guides/) | Technical contract specifications (schemas, APIs, CLI) and step-by-step modification playbooks populated as implementation progresses. |

Original input documents are preserved untouched in [`sources/`](./sources/).

---

## Manual Map

### 1. Architecture Blueprint (`architecture/` — arc42)

| # | Section | What It Covers |
| --- | --- | --- |
| 01 | [Introduction and Goals](./architecture/01_introduction_and_goals.md) | Product goals, core quality goals, and stakeholders |
| 02 | [Architecture Constraints](./architecture/02_constraints.md) | Hard technical, operational, and security invariants |
| 03 | [Context and Scope](./architecture/03_context_and_scope.md) | **In-scope / Optional / Proposed / Deferred assessment**, C4 Context diagram, external interfaces |
| 04 | [Solution Strategy](./architecture/04_solution_strategy.md) | Core architectural strategy and proposed implementation stack |
| 05 | [Building Block View](./architecture/05_building_block_view.md) | C4 Container & Component decomposition and module responsibilities |
| 06 | [Runtime View](./architecture/06_runtime_view.md) | Agent Bundle lifecycle state machine, coding bundle, escalation, recovery, and harness swap flows |
| 07 | [Deployment View](./architecture/07_deployment_view.md) | Local-first native deployment topology, filesystem boundaries, opt-in remote endpoints |
| 08 | [Crosscutting Concepts](./architecture/08_crosscutting_concepts.md) | Domain model, durable messaging/outbox, recovery, workspace/security, versioning, memory, telemetry, evaluation, configuration |
| 09 | [Architecture Decisions](./architecture/09_architecture_decisions.md) | Traceability matrix linking every design decision to its MADR record |
| 10 | [Quality Requirements](./architecture/10_quality_requirements.md) | Quality attribute tree and the acceptance scenarios (`AT-01`–`AT-10`) |
| 11 | [Risks and Technical Debt](./architecture/11_risks_and_technical_debt.md) | Unvalidated prototypes, open technical questions (`OQ-01`–`OQ-14`), deferred scope |
| 12 | [Glossary](./architecture/12_glossary.md) | Canonical Lattice domain terms and definitions |

### 2. Architecture Decision Records (`decisions/` — MADR 4.0)

- [Decision Index](./decisions/README.md) — Status lifecycle (`accepted`, `proposed`, `deprecated`, `superseded`) and full ADR table.
- [MADR Template](./decisions/template.md) — Copy this when proposing or recording a new decision.

### 3. Technical Reference & Change Guides (`reference/`, `guides/` — Diátaxis)

- [Reference Index](./reference/README.md) — All 7 v1 technical reference specifications (`agent-bundle-schema`, `socket-api`, `storage-schema`, `adapter-contract`, `configuration`, `telemetry-and-eval`, `cli-and-tui`), Draft 2020-12 JSON Schemas, SQLite DDL, and Spike A–C reports.
- [Guides Index](./guides/README.md) — Task-oriented playbooks, starting with the [v1 MVP Quickstart Guide](./guides/quickstart-mvp.md).

---

## For Future Agents: How to Use and Maintain This Manual

### Authority Hierarchy

When making design or code changes, treat documentation according to its status:

1. **Invariants (Must Not Violate):** [`02_constraints.md`](./architecture/02_constraints.md) and ADRs with `status: accepted`. Changing an accepted invariant requires writing a new ADR that supersedes the prior one and obtaining explicit approval.
2. **Provisional Choices (Verify Before Committing):** Items marked **Proposed** (including [ADR-0008](./decisions/0008-proposed-implementation-stack.md)) and open questions in [`11_risks_and_technical_debt.md`](./architecture/11_risks_and_technical_debt.md). Validate via prototypes or confirm with the project owner before locking them into code contracts.
3. **Frozen Source Inputs:** [`sources/`](./sources/) holds the original v0.1 PDFs for historical traceability; do not edit them.

### Reading Routing Table (Before Modifying a Subsystem)

| If You Are Changing... | Read First |
| --- | --- |
| Daemon / TUI boundary or local socket API | [05 Building Blocks](./architecture/05_building_block_view.md), [07 Deployment](./architecture/07_deployment_view.md), [ADR-0001](./decisions/0001-local-first-daemon-and-tui.md), [ADR-0008](./decisions/0008-proposed-implementation-stack.md), [ADR-0013](./decisions/0013-local-socket-protocol-and-auth.md), [Socket API Spec](./reference/socket-api.md) |
| Agent Bundle definitions, registry, versioning, or engine | [06 Runtime View](./architecture/06_runtime_view.md), [08 Crosscutting](./architecture/08_crosscutting_concepts.md), [ADR-0002](./decisions/0002-predefined-versioned-bundles.md), [ADR-0004](./decisions/0004-event-driven-runtime-and-reasoning.md), [ADR-0010](./decisions/0010-agent-bundle-format.md), [ADR-0012](./decisions/0012-nested-bundle-semantics-and-step-graph.md), [Agent Bundle Schema](./reference/agent-bundle-schema.md) |
| Seats, mailboxes, or harness adapters (Codex, OpenCode, future) | [05 Building Blocks](./architecture/05_building_block_view.md), [06 Runtime View](./architecture/06_runtime_view.md), [ADR-0003](./decisions/0003-seats-and-replaceable-harnesses.md), [ADR-0009](./decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0015](./decisions/0015-harness-adapter-contract-and-swap-fidelity.md), [Adapter Contract](./reference/adapter-contract.md) |
| Coordinator, Orchestrator, or escalation policies | [02 Constraints](./architecture/02_constraints.md), [06 Runtime View](./architecture/06_runtime_view.md), [ADR-0004](./decisions/0004-event-driven-runtime-and-reasoning.md), [ADR-0005](./decisions/0005-workspace-isolation-and-security-boundary.md) |
| Persistence, checkpoints, crash recovery, or remote backup | [08 Crosscutting](./architecture/08_crosscutting_concepts.md), [10 Quality](./architecture/10_quality_requirements.md), [ADR-0006](./decisions/0006-state-recovery-and-optional-replication.md), [ADR-0014](./decisions/0014-durable-storage-and-artifact-layout.md), [Storage Schema](./reference/storage-schema.md) |
| Git worktrees, artifact storage, or permissions/sandboxing | [02 Constraints](./architecture/02_constraints.md), [08 Crosscutting](./architecture/08_crosscutting_concepts.md), [ADR-0005](./decisions/0005-workspace-isolation-and-security-boundary.md), [ADR-0016](./decisions/0016-worktree-sandboxing-config-and-secrets.md), [Configuration & Workspaces](./reference/configuration.md) |
| Platform matrix, v1 phasing, or scope boundaries | [03 Context & Scope](./architecture/03_context_and_scope.md), [07 Deployment](./architecture/07_deployment_view.md), [ADR-0009](./decisions/0009-platform-v1-scope-and-adapter-priority.md) |
| Semantic memory, telemetry/OTLP, or native evaluation | [08 Crosscutting](./architecture/08_crosscutting_concepts.md), [ADR-0007](./decisions/0007-optional-memory-telemetry-and-evaluation.md), [ADR-0009](./decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0017](./decisions/0017-telemetry-and-evaluation-guardrails.md), [Telemetry & Evaluation](./reference/telemetry-and-eval.md) |

### Documentation Maintenance Protocol (Required With Code Changes)

When implementing or modifying Lattice:

1. **New architectural decision or locking a proposed choice** -> Add or update an ADR in `decisions/` and update [`09_architecture_decisions.md`](./architecture/09_architecture_decisions.md) and [`11_risks_and_technical_debt.md`](./architecture/11_risks_and_technical_debt.md).
2. **New component, changed boundary, or updated runtime flow** -> Update [`05_building_block_view.md`](./architecture/05_building_block_view.md) and/or [`06_runtime_view.md`](./architecture/06_runtime_view.md).
3. **Finalized schema, protocol, or CLI interface** -> Add the specification under `reference/` and link it from [`reference/README.md`](./reference/README.md).
4. **Repeatable extension pattern established** (e.g., adding a harness adapter or bundle step) -> Document the recipe under `guides/` and link it from [`guides/README.md`](./guides/README.md).
5. **New domain concept** -> Add its canonical definition to [`12_glossary.md`](./architecture/12_glossary.md).
