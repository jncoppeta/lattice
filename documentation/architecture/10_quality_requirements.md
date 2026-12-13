# 10. Quality Requirements

## 10.1 Quality Tree

```mermaid
flowchart LR
    Q["Lattice Quality"]
    Q --> R["Reliability & Durability"]
    Q --> D["Determinism & Efficiency"]
    Q --> O["Local-First Operability"]
    Q --> E["Extensibility & Portability"]
    Q --> S["Security & Bounded Autonomy"]

    R --> R1["Zero loss of acknowledged messages on crash"]
    R --> R2["TUI detach/reattach without interruption"]
    R --> R3["Safe external side-effect reconciliation"]

    D --> D1["Daemon is single source of truth"]
    D --> D2["Zero continuous LLM polling"]
    D --> D3["Pinned bundle versions per run"]

    O --> O1["No mandatory containers / DB servers / cloud"]
    O --> O2["Clean operation with optional modules disabled"]
    O --> O3["Local-only evaluation from local traces"]

    E --> E1["Swap harnesses in persistent seat"]
    E --> E2["Uniform single / multi / nested Agent Bundle API"]
    E --> E3["Explicit hook adapters with capability reporting"]

    S --> S1["Git worktrees separate from runtime permissions"]
    S --> S2["Escalation policy cannot grant permissions"]
    S --> S3["Evaluator cannot expand own authority"]
    S --> S4["Secrets separated & redacted from exports"]
```

---

## 10.2 Acceptance Scenarios

Derived from `system_architecture.pdf` §13 (`AT-01`–`AT-09`) and [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md) (`AT-10`). These ten scenarios form Lattice's baseline end-to-end acceptance suite:

| ID | Acceptance Scenario | Quality Focus | Primary Subsystems Exercised |
| --- | --- | --- | --- |
| **AT-01** | **Single-agent & planner/coder/reviewer Agent Bundles:** Run both a single-agent bundle and a multi-agent planner/coder/reviewer Agent Bundle using the same invocation interface. | Determinism, Uniform Contracts | Orchestrator, Registry, Engine, Seats, Adapters |
| **AT-02** | **TUI detach/reattach continuity:** Close and reopen the TUI client during an active Bundle Run without interrupting running steps or agent processes. | Durability, Operability | TUI Client, Daemon, Local Socket API, PTY |
| **AT-03** | **Crash and restore of a blocked Agent Bundle:** Crash and restart the daemon while an Agent Bundle is blocked waiting for input/review, and restore it without losing acknowledged messages or checkpoints. | Reliability, Durability | Engine, Durable State Store, Outbox, Mailboxes |
| **AT-04** | **Cross-harness swap within a seat:** Swap the harness occupying a persistent seat (e.g., Codex -> OpenCode) and resume with documented context fidelity. | Extensibility, Seat Continuity | Seat Manager, Harness Adapters, Transcript Store |
| **AT-05** | **Concurrent isolated code modifications:** Run concurrent code-modifying agents without shared-worktree conflicts, with explicit commit/patch handoff. | Isolation, Concurrency | Workspace Manager, Git Worktrees, Artifact Store |
| **AT-06** | **Escalation and resume loop:** Trigger a clarification/escalation from a blocked agent through the Coordinator and Orchestrator to the user, return the answer via durable mailbox, and resume execution. | Event-Driven Judgment | Engine, Coordinator, Orchestrator, Mailboxes |
| **AT-07** | **Version pinning of running Agent Bundles:** Edit an Agent Bundle to create a new version while a run is active; confirm the active run stays pinned to its original version while new runs use the updated version. | Determinism, Versioning | Registry, Engine, Durable State Store |
| **AT-08** | **Clean execution with optional modules disabled:** Disable semantic memory, remote replication, and remote telemetry/integrations and confirm Agent Bundles execute, recover, and run local search cleanly. | Local-First Operability | Memory, Replication, Telemetry, Engine |
| **AT-09** | **Local trace evaluation:** Run the native Evaluation Agent Bundle on a completed run using only local traces and transcripts (no hosted backend), producing bounded recommendations/versioned updates. | Local Observability, Bounded Autonomy | Local Telemetry, Evaluation Bundle, Registry |
| **AT-10** | **Live TUI Bundle Graph visualization:** Inspect a running multi-step Bundle Run (with parallel branches, a bounded review loop, and a nested bundle) in the TUI Bundle Graph view, displaying live step states, edges, cycle iteration counts (`k / max_iterations`), and drill-down into nested graphs and Seat panes ([ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)). | Operability, Observability | TUI Client, Daemon Socket API, Execution Engine |

---

## 10.3 Deferred Quality Targets

- **Resource governance SLAs** (budgets, cost caps, concurrency limits, execution timeouts): Deferred per `design_decisions.pdf`.
- **Backup RPO / RTO targets:** Deferred per `system_architecture.pdf` §8.
- **Terminal latency & visual fidelity benchmarks** (color fidelity, resize responsiveness, input latency): To be measured in the `libghostty` + Ratatui prototype (`OQ-01`).
