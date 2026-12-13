# 06. Runtime View

This section documents how Lattice's building blocks interact dynamically at runtime across its core execution scenarios.

---

## 6.1 Proposed Bundle Run Lifecycle

Status: **Proposed** (`system_architecture.pdf` §4). Transitions and artifact references are committed atomically alongside outbound events via a durable outbox.

```mermaid
stateDiagram-v2
    [*] --> queued: Orchestrator selects Agent Bundle<br/>(pinned to definition version)
    queued --> running: Runtime initializes run,<br/>seats, and initial step
    running --> waiting: Clarification needed /<br/>Escalation / Pending approval /<br/>Waiting for review
    waiting --> running: Durable mailbox response<br/>or approval received
    running --> completed: Completion criteria<br/>& validation satisfied
    running --> failed: Unrecoverable step error<br/>or exhausted retries
    waiting --> failed: Failure during blocked state
    queued --> cancelled: Cancellation requested
    running --> cancelled: Cancellation requested
    waiting --> cancelled: Cancellation requested
    completed --> [*]
    failed --> [*]
    cancelled --> [*]
```

---

## 6.2 Scenario 1 — Reference Coding Bundle (Planner / Coder / Reviewer)

Derived directly from `system_architecture.pdf` §5 (`AT-01`, `AT-06`):

```mermaid
sequenceDiagram
    actor User
    participant Orch as Orchestrator
    participant Reg as Registry
    participant Eng as Runtime Engine
    participant Plan as Seat: Planner
    participant Code as Seat: Coder (Git Worktree)
    participant Coord as Coordinator (Dormant)
    participant Rev as Seat: Reviewer

    User->>Orch: Request implementation
    Orch->>Reg: Discover predefined coding bundle
    Reg-->>Orch: Agent Bundle definition (version pinned)
    Orch->>Eng: Start Bundle Run (requirements)
    Eng-->>Orch: Run ID

    Eng->>Eng: Create run, Coordinator, Planner/Coder/Reviewer seats
    Eng->>Plan: Delegate planning step (durable mailbox)
    Plan->>Eng: Write plan artifact + emit completion
    Eng->>Eng: Validate handoff contract & checkpoint

    Eng->>Code: Provision isolated Git worktree + delegate coding step
    Note over Code: Coder works in isolated worktree

    opt Clarification needed
        Code->>Eng: Emit clarification message
        Eng->>Coord: Wake dormant Coordinator (event)
        alt Answerable within escalation policy
            Coord->>Eng: Response (within policy, no permission expansion)
            Eng->>Code: Deliver response via durable mailbox
        else Exceeds policy / needs user decision
            Coord->>Orch: Escalate question
            Orch->>User: Ask clarifying question
            User->>Orch: Answer
            Orch->>Eng: Deliver escalation response
            Eng->>Code: Deliver response via durable mailbox
        end
    end

    Code->>Eng: Emit commit/patch + test results + completion
    Eng->>Eng: Validate handoff & checkpoint
    Eng->>Rev: Delegate review (plan + implementation references)

    alt Reviewer rejects
        Rev->>Eng: Rejection + structured feedback
        Eng->>Code: Route feedback back to Coder (per definition loop rules)
    else Reviewer accepts
        Rev->>Eng: Acceptance + completion
        Eng->>Eng: Complete run & checkpoint
        Eng->>Orch: Concise outcome + artifact references
        Orch->>User: Present outcome (full transcripts available on demand)
    end
```

**Key runtime invariants:**
- Neither the Coordinator nor the Orchestrator polls agent transcripts continuously (`CON-04`).
- Periodic computational **watchdogs** detect stalled seats or crashed processes without routinely invoking LLM inference.
- Explicit lifecycle hooks/events drive transitions; terminal screen inference is never used for critical transitions (`CON-09`).

---

## 6.3 Scenario 2 — TUI Disconnect / Reconnect & Crash Recovery

Covers `AT-02` (close/reopen TUI) and `AT-03` (crash and restore a blocked Agent Bundle without losing acknowledged messages):

```mermaid
sequenceDiagram
    participant TUI as TUI Client
    participant Daemon as Lattice Daemon
    participant DB as Durable State + Outbox
    participant Seat as Seat / Harness Process

    Note over TUI,Seat: Normal TUI detachment
    TUI--xDaemon: TUI disconnects / closes
    Note over Daemon,Seat: Daemon & agent PTYs continue uninterrupted
    TUI->>Daemon: Reconnect over local socket API
    Daemon->>DB: Load bundle graph and tree, pending approvals, seat transcripts
    Daemon-->>TUI: Attach to live PTY screen states & runtime events

    Note over Daemon,Seat: Daemon restart / crash recovery
    Daemon->>DB: Read checkpoints, active runs, seats, durable outbox, pending messages
    Daemon->>Seat: Reconcile live OS/PTY processes vs. persisted seat state
    Daemon->>DB: Re-dispatch unacknowledged outbox messages (deduplicated by message ID)
    Daemon->>Daemon: Resume unfinished steps & restore Orchestrator context
    Note over Daemon: External side effects reconciled via idempotency keys (never blindly replayed)
```

---

## 6.4 Scenario 3 — Harness Swap Within a Persistent Seat

Covers `AT-04` (swap harnesses in a seat with documented context fidelity):

1. Seat `S` is currently occupied by Agent Instance `A1` (e.g., Codex) and has continuously persisted its normalized transcript, context, and durable mailbox entries in the Durable State Store.
2. Instance `A1` exits, fails, or is explicitly swapped out for Agent Instance `A2` using a different harness (e.g., OpenCode).
3. Seat `S` retains its logical Seat ID, durable mailbox (pending messages stay addressed to `S`), and persisted transcript/artifact history.
4. Because native harness session IDs are not portable across different harnesses, the `A2` adapter reconstructs context from the seat's normalized transcript/history and reports its supported capabilities (`system_architecture.pdf` §6). Exact cross-harness transcript normalization fidelity remains an open design topic (`OQ-02`).

---

## 6.5 Scenario 4 — Scheduled Native Evaluation

Covers `AT-09` (evaluate a completed run from local traces):

1. A user-configured schedule (or manual trigger) invokes the **Evaluator** as a native Lattice Agent Bundle using the same Runtime, Seat, and step-contract primitives.
2. The Evaluator reads local persistent traces, transcripts, and run outcomes (no hosted backend required).
3. It diagnoses failures/regressions and produces improvement proposals governed by its natural-language **evaluation policy** and autonomy level:
   - **Recommend:** Store recommendations for user review.
   - **Request approval:** Create a pending approval item surfaced to the Orchestrator/TUI.
   - **Auto-apply (permitted changes only):** Validate (e.g., proposed baseline comparisons / regression tests — exact thresholds open in `OQ-11`), publish a **new bundle version**, and preserve rollback to prior versions.
4. Running Agent Bundles remain pinned to their prior version (`CON-06`); the Evaluator cannot modify its own authority boundaries (`SEC-03`).
