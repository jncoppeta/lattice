# 08. Crosscutting Concepts

This section documents system-wide concepts and rules that span multiple building blocks. Future agents modifying any subsystem must preserve these cross-cutting invariants.

---

## 8.1 Domain Model

The twelve canonical domain entities defined in `system_architecture.pdf` §3 (see also [12. Glossary](./12_glossary.md)):

```mermaid
erDiagram
    REGISTRY ||--o{ AGENT_BUNDLE : catalogs
    AGENT_BUNDLE ||--o{ BUNDLE_RUN : "pins immutable version"
    AGENT_BUNDLE ||--|{ STEP : declares
    BUNDLE_RUN ||--|| COORDINATOR : "has per-run"
    BUNDLE_RUN ||--o{ SEAT : allocates
    BUNDLE_RUN ||--|| WORKSPACE : configures
    SEAT ||--o| AGENT_INSTANCE : "occupied by (replaceable)"
    AGENT_DEFINITION ||--o{ AGENT_INSTANCE : instantiates
    ORCHESTRATOR ||--o{ BUNDLE_RUN : initiates
    ORCHESTRATOR ||--o{ COORDINATOR : "receives escalations from"
    RUNTIME ||--o{ BUNDLE_RUN : executes
    EVALUATOR ||--o{ AGENT_BUNDLE : "proposes new versions for"
```

---

## 8.2 Agent Bundle Execution Contracts & Versioning

- **Uniform invocation interface:** Single-agent Agent Bundles, multi-agent bundles, and nested Agent Bundles expose identical invocation contracts.
- **Required Agent Bundle declarations:** Discovery description and invocation criteria, inputs/outputs, agent roles, steps, transition conditions, validation (deterministic or explicit reasoning step), retry/loop rules, failure handling, workspace requirements, completion criteria, and natural-language escalation policy.
- **Authoring format ([ADR-0010](../decisions/0010-agent-bundle-format.md)):** Agent Bundle definitions are authored in **YAML (YAML 1.2 core schema) backed by a strict JSON Schema**, specified in [`reference/agent-bundle-schema.md`](../reference/agent-bundle-schema.md) and validated before Registry admission or execution.
- **Step topology & nested semantics ([ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)):** Hybrid named-step state machine (`agent`, `bundle`, `parallel` steps) with mandatory runtime-enforced `max_iterations` guards on every cycle. Nested Agent Bundles run with an isolated per-run Coordinator (bubbling escalations to parent Coordinator -> Orchestrator), explicit workspace binding (no implicit write inheritance), cascading parent -> child cancellation, and parent-handled child failure transitions.
- **Immutable version pinning (`CON-06`):** Each `BundleRun` pins the exact `AgentBundle` version active at start time. Editing an Agent Bundle publishes a new version for future runs and preserves rollback history.

---

## 8.3 Structured Messaging & Durable Outbox

- **Logical addressing (`CON-08`):** Messages address logical **Seat IDs**, never transient OS PIDs or native harness session IDs.
- **Proposed message envelope (`system_architecture.pdf` §6):**
  - `message_id`
  - `source_seat_id`, `destination_seat_id`
  - `run_id`, `correlation_id`
  - `type`
  - `timestamp`
  - `payload` or artifact references
  - `delivery_status`
- **Core message types:** `delegation`, `progress`, `completion`, `failure`, `clarification`, `response`, `escalation`, `cancellation`.
- **Delivery guarantees:** Persist before delivery; acknowledge receipt; deduplicate retries by `message_id`.
- **Transactional atomicity:** Commit state mutations and outbound messages together via a **durable outbox** (or equivalent transactional mechanism) so crashes cannot cause "state changed without message" or "phantom message without state change."
- **Wire protocol & A2A alignment ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)):** Specified in [`reference/socket-api.md`](../reference/socket-api.md) — JSON-RPC 2.0 (NDJSON) over `control.sock` with A2A-aligned `Part`/`Artifact` payloads, dedicated binary-framed PTY streaming on `pty.sock`, and defense-in-depth auth (`0700`/`0600` + OS peer UID check + role/seat-scoped tokens).

---

## 8.4 Persistence, Recovery & Idempotency

- **Local authoritative state:**
  - **Structured store (proposed: SQLite):** Agent Bundle definitions & versions, runs, steps, seats, messages/outbox, transcripts, checkpoints, trace indexes, pending approvals.
  - **Filesystem artifact store:** Large outputs (plans, logs, patches, test outputs) referenced by DB records.
- **Streaming transcript persistence:** Persist transcript updates as received from adapters; exact crash-loss bounds depend on each adapter's streaming guarantees.
- **Recovery protocol (`CON-07`):**
  1. Resume from durable state (checkpoints, mailboxes, pending decisions) — **never** from transcript reconstruction alone.
  2. Reconcile still-running OS/PTY processes against persisted seats.
  3. Recover and re-dispatch unacknowledged outbox messages with deduplication.
  4. Resume unfinished steps and restore Orchestrator context.
- **External side effects:** Never assume external side effects (git pushes, remote API calls, shell commands) are safe to replay blindly; require **idempotency keys** or explicit reconciliation.

---

## 8.5 Workspace Isolation & Security

- **Workspace access modes (declared per Agent Bundle):**
  - **Code-modifying agents:** Isolated Git worktree per agent. Handoffs explicitly reference commits or patches, with explicit integration and conflict handling (`OQ-07` / `OQ-08`).
  - **Read-only troubleshooting/investigation:** May access shared repositories, logs, and data sources.
  - **All runs:** Receive durable per-run artifact storage.
- **Defense-in-depth boundaries:**
  - **Git worktrees ≠ security (`SEC-01`):** Enforce filesystem, tool, and credential permissions independently of Git worktrees, with optional OS sandboxing (`OQ-08`).
  - **Escalation policy ≠ permissions (`SEC-02`):** Natural-language escalation policy guides Coordinator judgment only; it cannot grant additional runtime permissions.
  - **Opt-in egress & secret redaction (`SEC-04`):** Remote model, backup, and telemetry endpoints are opt-in; secrets live separately from execution records and must be redacted before any export.

---

## 8.6 Terminal Emulation vs. Structured State

- Active agent instances run inside PTYs with independent terminal screen emulation (proposed: `libghostty`) rendered into panes by the TUI client (proposed: Ratatui).
- **Strict separation (`CON-02`, `CON-09`):**
  - **Terminal output** is for human inspection and interactive PTY I/O.
  - **Structured transcripts and runtime events** come from explicit harness hooks/events and drive bundle state transitions.
  - Terminal screen detection is allowed **only** as a degraded display-status fallback, never for authoritative bundle transitions.
- A persistent Seat can be reopened in the TUI even after its underlying OS process has exited.

---

## 8.7 Persistent Memory (Always-On Basic vs. Opt-In Semantic)

- **Always-on baseline (`CON-10`):** Persisted transcripts and keyword retrieval are always available without extra models or services.
- **Opt-in semantic memory:**
  - Stores **episodic events**, **semantic facts**, and **procedural lessons** behind a common memory interface.
  - Agents query through the common interface; the Orchestrator may retrieve relevant memories prior to delegation.
  - A background **consolidation bundle** extracts, deduplicates, and updates memories with provenance.
  - Proposed retrieval: hybrid keyword + vector search, metadata filters, and reranking (`Mem0` is an implementation candidate, not a commitment).
  - Embedding, reranking, and extraction models are configurable local or remote endpoints.
- **Non-authoritative guarantee:** Semantic memory is derived knowledge, never authoritative execution state; disabling it must never break execution or crash recovery (`AT-08`).

---

## 8.8 Observability & Native Evaluation

- **Telemetry:**
  - OpenTelemetry-compatible traces and events across runtime, Agent Bundles, agent invocations, and messaging.
  - Consistent required tags: `bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`.
  - Recorded metrics: latency, token usage, cost, outcomes, errors — **unavailable harness metrics must remain `unknown`** (`CONV-02`).
  - Global configuration governs local persistence (always sufficient for evaluation) and opt-in OTLP export (e.g., Langfuse). Advanced integrations are low priority.
- **Native Evaluation:**
  - Implemented as a standard Lattice Agent Bundle (same primitives, seats, contracts) on user-configurable schedules.
  - Evaluates local traces, transcripts, and outcomes.
  - Governed by a natural-language evaluation policy specifying autonomy levels:
    1. **Recommend** changes.
    2. **Request approval** before publishing.
    3. **Auto-apply** permitted changes after validation (proposed safeguards: baseline comparisons and regression tests; exact metrics/thresholds open in `OQ-11`).
  - Publishes new bundle versions, retains rollback, and is hard-blocked from expanding its own authority (`SEC-03`).

---

## 8.9 Configuration Model

Configuration is cleanly split into two scopes (`system_architecture.pdf` §12):

| Scope | Settings Controlled |
| --- | --- |
| **Global Configuration** | Storage paths, harness adapters & defaults, local/remote model endpoints, optional semantic memory, optional remote replication, telemetry storage & OTLP export, evaluation scheduling. |
| **Bundle Configuration** | Discovery description & invocation criteria, inputs/outputs, steps, agent roles, step execution contracts, transitions/validation/retries, workspace requirements, natural-language escalation policy. |

*Note:* Resource governance enforcement settings (budgets, cost caps, concurrency limits, execution timeouts) are explicitly deferred (`system_architecture.pdf` §12). Basic stall watchdogs and failure detection remain in scope.
