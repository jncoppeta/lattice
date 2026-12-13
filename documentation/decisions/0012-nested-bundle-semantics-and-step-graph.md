---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-06, step graph research, and TUI visualization]
---

# ADR-0012: Nested Bundle Semantics, Step State-Machine Topology, and TUI Bundle Graph Visualization

## Context and Problem Statement

Finalizing the strict JSON Schema for Agent Bundles (`reference/agent-bundle-schema.md`) required settling three coupled design questions (`OQ-06`):

1. How Coordinator judgment, escalations, workspace permissions, cancellations, and failures behave when a parent Agent Bundle invokes a **Nested Agent Bundle**.
2. How steps, conditional branches, concurrent isolated-worktree execution (`AT-05`), and review-rejection loops (`reviewer -> coder`) are represented cleanly in YAML while guaranteeing deterministic checkpointing (`CON-07`) and preventing runaway LLM cycles.
3. How operators inspect non-linear bundle graphs (branches, parallel fan-out, review loops, nested runs) live in the TUI.

## Considered Options

- **Nested Coordinator & Escalation:** **Isolated per-run Coordinator bubbling up parent chain** vs. shared root Coordinator vs. direct-to-Orchestrator bypass.
- **Nested Workspace & Lifecycle:** **Explicit workspace binding + cascading cancellation + parent-handled failure** vs. implicit write inheritance vs. detached child lifecycles.
- **Step Topology:** **Hybrid Named-Step State Machine + first-class `parallel` + mandatory runtime cycle guards** vs. strict DAG (breaks review loops) vs. ordered sequential pipeline with ad-hoc jumps.

## Decision Outcome

1. **Nested Coordinator & Escalation (`OQ-06` resolved):**
   - Each nested Bundle Run receives its own isolated **Coordinator** governed by the child bundle's natural-language escalation policy.
   - Unresolved escalations bubble up to the **parent Coordinator** first, then up the ancestor chain to the **Orchestrator** / user.
2. **Nested Workspace, Cancellation & Failure (`OQ-06` resolved):**
   - **Explicit workspace binding:** Child bundles never implicitly inherit parent write access or runtime permissions (`SEC-01`). The parent step explicitly binds input repository/artifact references; the child declares its own workspace mode (e.g., `isolated_worktree` or `shared_read_only`).
   - **Cascading cancellation:** Cancelling a parent Bundle Run automatically cascades cancellation to all active child Bundle Runs with durable checkpointing.
   - **Parent-handled child failure:** A failed child Bundle Run returns a `failed` step outcome to the invoking parent step so the parent's `on_failure` / retry contract decides whether to retry, route to a fallback step, escalate, or fail the parent run.
3. **Step Transition & Loop Topology:**
   - Adopt a **Hybrid Named-Step State Machine** combining CNCF Serverless Workflow 1.0 / AWS ASL state-machine clarity with bounded agentic review cycles:
     - Explicit `entry` step ID plus a named `steps` map (1:1 mapping to deterministic Runtime checkpoints).
     - Three first-class step kinds: `agent` (occupies a Seat), `bundle` (invokes a pinned Nested Agent Bundle), and `parallel` (concurrent branches with isolated Seats/worktrees and explicit fan-in `failure_mode: fail_fast | wait_all`).
     - Declarative transitions (`on_pass`, `on_reject`, `on_failure`, optional conditional branches) to named steps or terminal outcomes (`$complete`, `$fail`, `$escalate`).
     - **Mandatory runtime-enforced cycle guards:** Any transition creating a cycle in the step graph **must** declare a hard `max_iterations` bound and `on_exhausted` handling (`escalate` or `fail`), counted deterministically by the Execution Engine (never trusted to agent output).
4. **Required TUI Bundle Graph Visualization:**
   - The TUI **must** provide a live **Bundle Graph view** visualizing the step state machine — showing step nodes, transition edges, active/completed/blocked/failed states, parallel branches, cycle iteration counts (`k / max_iterations`), and drill-down into nested Bundle Runs and individual Seat panes (`AT-10`).

### Consequences

* **Good**, because nested Agent Bundles remain encapsulated, reusable, and least-privilege — safe to compose without leaking permissions or bypassing parent escalation policy.
* **Good**, because single-agent bundles, linear chains, review-rejection loops (`reviewer -> coder`), and concurrent isolated-worktree execution (`AT-05`) all share one unified, strictly validated YAML schema.
* **Good**, because every step ID and cycle counter lives in deterministic Runtime state, making atomic checkpointing and crash recovery (`CON-07`, `AT-03`) straightforward.
* **Good**, because requiring a live TUI Bundle Graph view prevents non-linear state machines from becoming opaque to operators.
* **Bad / Trade-off**, because static validation must perform graph checks beyond JSON Schema alone (reachability from `entry`, valid target IDs, and mandatory `max_iterations` on every back-edge/cycle), and the TUI must implement terminal-friendly graph rendering (`Ratatui`).

### Invariants Enforced

* Nested child runs never implicitly inherit parent write permissions (`SEC-01`).
* No cycle may exist in an Agent Bundle graph without an explicit runtime-enforced `max_iterations` ceiling and `on_exhausted` transition.
* Cycle iteration counters are mutated strictly by the deterministic Execution Engine, never by agent reasoning output.
* The TUI must render a live visual representation of the Bundle Graph (`AT-10`).

## Links & Open Items

* Resolves: `OQ-06`
* Implemented by: [`reference/agent-bundle-schema.md`](../reference/agent-bundle-schema.md), [`reference/schemas/agent-bundle.v1.schema.json`](../reference/schemas/agent-bundle.v1.schema.json)
* Related: [ADR-0002](./0002-predefined-versioned-bundles.md), [ADR-0010](./0010-agent-bundle-format.md), [ADR-0011](./0011-rename-workflow-to-agent-bundle.md), [10. Quality Requirements](../architecture/10_quality_requirements.md)
