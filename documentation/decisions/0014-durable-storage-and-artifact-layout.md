---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-07, design_decisions.pdf, system_architecture.pdf §8 §10-11]
---

# ADR-0014: Durable Local Storage Contract, Strict Outbox Durability, FTS5 Search, and Artifact Store Layout

## Context and Problem Statement

Lattice's local-first daemon requires transactional crash recovery across state transitions, checkpoints, durable mailboxes, streaming transcripts, local traces, and large run outputs without an external database server (`CON-01`, `CON-07`, `ADR-0006`). Finalizing `reference/storage-schema.md` (`OQ-07`) required settling:

1. How structured state and always-on transcript keyword search (`CON-10`, `AT-08`) are persisted.
2. How per-run filesystem artifacts (plans, logs, patches, test reports) are laid out and verified on disk.
3. The crash-durability profile and schema migration strategy for the local embedded database.

## Considered Options

- **Transcripts & Keyword Search:** **Relational + outbox contract targeting SQLite WAL + built-in FTS5 (kept `proposed` in `ADR-0008` until Stage 1 spike validates it)** vs. append-only JSONL files on disk with external grep vs. DB-agnostic spec only.
- **Artifact Store Layout:** **Per-run artifact directories (`runs/<run_id>/artifacts/<name>`) with atomic write-then-rename and `sha256` + `size_bytes` in DB** vs. content-addressed blob store + hardlinks vs. blob-only store.
- **Durability & Migrations:** **Strict durability (`WAL` + `synchronous=FULL` + single-writer serialized daemon connection) + forward-only numbered SQL migrations with automatic pre-migration DB backup** vs. `synchronous=NORMAL` vs. two-tier async transcript durability.

## Decision Outcome

1. **Relational + Outbox Contract with SQLite WAL + FTS5 Binding (`OQ-07` resolved):**
   - Specify a strict relational + durable outbox contract covering immutable Agent Bundle versions, Bundle Runs, step executions, deterministic runtime cycle counters (`ADR-0012`), atomic checkpoints, logical Seats, replaceable Agent Instances (storing `sha256(seat_token)` hashes, never plaintext tokens), durable mailbox/outbox messages, normalized transcripts with built-in **FTS5 full-text keyword search** (`CON-10`, `AT-08`), artifact indexes, approvals/escalations, local OpenTelemetry traces (`AT-09`), and external side-effect idempotency keys.
   - Target **SQLite in WAL mode** as the primary proposed v1 implementation binding (the SQLite crate/stack choice itself remains `proposed` in [ADR-0008](./0008-proposed-implementation-stack.md) until Stage 1 spike validation completes).
2. **Per-Run Artifact Directory Layout:**
   - Store large outputs directly under `<data_dir>/runs/<run_id>/artifacts/<name>` via **atomic write-then-rename** (`tmp` -> `fsync` -> `rename`), recording `sha256` and `size_bytes` in the DB `artifacts` table for integrity verification and future incremental backup (`OQ-09`).
3. **Strict Durability & Safe Forward-Only Migrations:**
   - Serialize all daemon writes through a single writer connection with `PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;` so every committed checkpoint, outbox entry, approval, and transcript record survives both process crash and sudden power loss (`AT-03`).
   - Apply **forward-only numbered SQL migrations** (`0001_*.sql`, ...) tracked in `schema_migrations`, automatically writing a pre-migration database backup under `<data_dir>/state/backups/` before executing any pending migration on daemon startup.

### Consequences

* **Good**, because a single atomic database transaction commits step state changes, cycle counter increments, checkpoints, and outbound durable mailbox messages together (`CON-07`).
* **Good**, because built-in FTS5 delivers always-on keyword transcript search with zero extra services when optional semantic memory is disabled (`CON-10`, `AT-08`).
* **Good**, because per-run artifact directories stay immediately inspectable from any shell while preserving cryptographic integrity (`sha256`).
* **Good**, because automatic pre-migration backups protect durable user state across daemon upgrades.
* **Bad / Trade-off**, because `synchronous=FULL` has higher per-transaction fsync latency than `NORMAL` (can be benchmarked during the Stage 1 spike; transcript streaming may batch within short bounded intervals only if crash-loss bounds are explicitly documented per `system_architecture.pdf` §8).

### Invariants Enforced

* State transitions, cycle counter mutations, checkpoints, and outbound durable messages must commit in a single atomic transaction.
* No plaintext `seat_token` or external secret is persisted in the state database (`SEC-04`); only token hashes are stored for validation.
* Artifacts are never referenced in DB state until written and atomically renamed on disk with verified `sha256` and `size_bytes`.
* Unavailable harness telemetry metrics remain `NULL` (`unknown`), never fabricated (`CONV-02`).

## Links & Open Items

* Resolves: `OQ-07`
* Implemented by: [`reference/storage-schema.md`](../reference/storage-schema.md), [`reference/schemas/storage.v1.sqlite.sql`](../reference/schemas/storage.v1.sqlite.sql)
* Related: [ADR-0006](./0006-state-recovery-and-optional-replication.md), [ADR-0008](./0008-proposed-implementation-stack.md), [ADR-0013](./0013-local-socket-protocol-and-auth.md)
