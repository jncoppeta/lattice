---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §8]
---

# ADR-0006: Durable State Recovery and Optional Single-Writer Remote Replication

## Context and Problem Statement

Multi-agent runs may block for hours waiting on reviews or user input and must survive daemon crashes, host reboots, or machine changes without losing acknowledged messages or replaying non-idempotent side effects.

## Considered Options

1. **Local durable database + filesystem artifact store + atomic state/outbox commits + streaming transcripts + optional single-writer async remote backup (e.g., S3)**
2. **Reconstructing bundle state solely from agent transcripts on restart**
3. **Active-active multi-device synchronized database**

## Decision Outcome

Chosen option: **1. Authoritative local durable state with atomic outbox recovery + optional single-writer async remote backup**, because resuming from explicit checkpoints and durable mailboxes guarantees deterministic crash recovery (`AT-03`), while single-writer async backup enables cross-device restore/resume without distributed consensus complexity.

### Consequences

* **Good**, because crashes cannot lose acknowledged messages or leave state transitions out of sync with outbound events (`CON-07`).
* **Good**, because streaming transcript persistence captures updates as they arrive while explicit checkpoints remain authoritative.
* **Good**, because optional remote replication (snapshots + incremental updates, retryable, encrypted, integrity-checked, versioned, including artifacts and recovery metadata) enables cross-device resume while keeping local state authoritative.
* **Bad / Trade-off**, because external side effects cannot be blindly replayed (requiring idempotency keys or explicit reconciliation), and simultaneous multi-device editing is deferred.

### Invariants Enforced

* `CON-07`: Resume from durable state (checkpoints, mailboxes, pending decisions), never transcript reconstruction alone; commit state changes and outbound events atomically via a durable outbox or equivalent.
* Local state remains authoritative; remote replication is opt-in and single-writer.
* Do not assume external side effects are safely replayable without idempotency keys or reconciliation.

## Links & Open Items

* [06. Runtime View (§6.3 TUI Disconnect/Reconnect & Crash Recovery)](../architecture/06_runtime_view.md)
* [07. Deployment View](../architecture/07_deployment_view.md)
* Open: `OQ-07` (SQLite schema/WAL/outbox), `OQ-09` (backup snapshot consistency & format); Deferred: RPO/RTO targets, simultaneous multi-device editing
