# Durable Storage Schema Reference (v1)

**Status:** Draft v1 (Active Reference — Proposed SQLite Binding)  
**Schema Version:** `1` (`0001_initial`)  
**Runnable DDL (Proposed SQLite Binding):** [`schemas/storage.v1.sqlite.sql`](./schemas/storage.v1.sqlite.sql)  
**Governing ADRs:** [ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md), [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md), [ADR-0008](../decisions/0008-proposed-implementation-stack.md), [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md), [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md), [ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md)

> **Stack Status Note:** The logical relational model, durability invariants, outbox semantics, and artifact layout below are **`accepted`** ([ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md)). The concrete **SQLite** implementation binding and Rust crate selection remain **`proposed`** in [ADR-0008](../decisions/0008-proposed-implementation-stack.md) until the Stage 1 spike validates them.

---

## 1. Local Data Directory Layout (Linux & macOS)

| Platform | Default Data Directory (`$LATTICE_DATA_DIR` overrides) | Dir Mode |
| --- | --- | --- |
| **Linux** | `$XDG_DATA_HOME/lattice` (fallback: `~/.local/share/lattice`) | `0700` |
| **macOS** | `~/Library/Application Support/Lattice` | `0700` |

### Subdirectory Structure

```text
<LATTICE_DATA_DIR>/                  (mode 0700)
├── state/
│   ├── lattice.db                   (SQLite primary database, mode 0600)
│   ├── lattice.db-wal               (SQLite Write-Ahead Log)
│   ├── lattice.db-shm               (SQLite WAL shared-memory index)
│   └── backups/
│       └── lattice-v<N>-<ts>.db     (Automatic pre-migration backups, mode 0600)
├── runs/
│   └── <run_id>/
│       └── artifacts/
│           ├── .tmp/                (Staging directory for atomic write-then-rename)
│           └── <artifact_name>      (Immutable per-run artifact files)
└── worktrees/
    └── <run_id>/
        └── <seat_id>/               (Managed Git worktrees for isolated_worktree steps)
```

> **Secret Separation (`SEC-04`):** Credentials and API keys are **never** stored inside `lattice.db`, `runs/`, or `worktrees/`. Only opaque secret reference names appear in Agent Bundle definitions, and only SHA-256 hashes of ephemeral `seat_token` values are stored in `agent_instances`.

---

## 2. Concurrency & Durability Profile (SQLite WAL)

The daemon owns a **single serialized writer connection** plus an optional pool of **read-only connections** (`SQLITE_OPEN_READONLY`) for concurrent TUI/CLI queries (`bundle.graph.get`, `seat.transcript.query`, local Evaluation reads).

### Mandatory Connection Pragmas

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;
```

- **Strict Crash & Power-Loss Durability (`ADR-0014`):** Every state transition, checkpoint, cycle counter increment, durable outbox insert, approval, and transcript commit uses `synchronous = FULL` on the serialized writer connection so acknowledged messages and checkpoints survive process crashes and unexpected power loss (`CON-07`, `AT-03`).
- **WAL Maintenance:** The daemon performs periodic passive WAL checkpoints (`PRAGMA wal_checkpoint(PASSIVE)`) when idle and truncating checkpoints on clean shutdown.

---

## 3. Logical Table Catalog

All 14 core tables plus 1 FTS5 virtual table are defined in [`schemas/storage.v1.sqlite.sql`](./schemas/storage.v1.sqlite.sql):

| Table | Primary Key | Purpose & Key Invariants |
| --- | --- | --- |
| `schema_migrations` | `version` | Forward-only migration ledger (`version`, `name`, `checksum_sha256`, `applied_at`). |
| `agent_bundles` | `(bundle_id, version)` | Immutable registered Agent Bundles (`CON-06`, `AT-07`): canonical YAML, parsed JSON, schema digest, discovery metadata, tags. Rows are never mutated in place. |
| `bundle_runs` | `run_id` | Active and historical Bundle Runs pinned to `(bundle_id, version)` with lifecycle status (`queued` \| `running` \| `waiting` \| `completed` \| `failed` \| `cancelled`), optional `parent_run_id` + `parent_step_id` (nested runs per `ADR-0012`), `inputs_json`, `outputs_json`. |
| `step_executions` | `(run_id, step_id, branch_id)` | Live execution status of every step/branch (`pending`..`cancelled`), `kind` (`agent` \| `bundle` \| `parallel`), `seat_id`, `child_run_id`, `attempt_count`, `worktree_path`, `outputs_json`, `last_error_json`. Powers instant `bundle.graph.get` rendering (`AT-10`). |
| `step_cycle_counters` | `(run_id, source_step_id, trigger, target_step_id)` | Runtime-owned cycle counters (`iterations`, `max_iterations`, `on_exhausted`) enforcing `ADR-0012` mandatory cycle guards. Mutated exclusively by the Execution Engine inside transition transactions. |
| `checkpoints` | `checkpoint_id` | Append-only atomic run checkpoints `(run_id, seq, current_step_id, run_status, state_json, created_at)` (`CON-07`, `AT-03`). |
| `seats` | `seat_id` | Stable logical Seat identities (`run_id`, `role`, `current_instance_id`, `current_harness`, `worktree_path`, `status`). Survives process exit and harness swaps (`CON-08`, `AT-04`). |
| `agent_instances` | `instance_id` | Replaceable harness processes occupying a Seat (`seat_id`, `harness`, `native_session_id`, `pid`, `seat_token_sha256`, `token_revoked_at`, `capabilities_json`, `status`, `exit_code`). |
| `durable_messages` | `message_id` | Unified **Durable Mailbox & Outbox** storing A2A-aligned envelopes (`run_id`, `correlation_id`, `source_seat_id`, `destination_seat_id`, `type`, `delivery_status`, `idempotency_key`, `parts_json`, `artifacts_json`, `outbox_dispatched_at`, `acked_at`). Primary key `message_id` enforces idempotent deduplication (`CON-07`). |
| `transcript_entries` | `entry_id` | Streaming normalized structured transcript turns per Seat (`run_id`, `seat_id`, `instance_id`, `seq`, `role`, `content_text`, `structured_json`, `created_at`). Source of truth for cross-harness context reconstruction (`AT-04`). |
| `transcript_entries_fts` | *(FTS5 virtual)* | Built-in **SQLite FTS5** external-content index over `transcript_entries(content_text)` kept synchronized via triggers for always-on keyword retrieval with zero external dependencies (`CON-10`, `AT-08`). |
| `artifacts` | `artifact_id` | Metadata index for per-run filesystem artifacts (`run_id`, `step_id`, `name`, `relative_path`, `mime_type`, `sha256`, `size_bytes`, `created_at`). |
| `approvals_and_escalations` | `record_id` | Durable pending/resolved escalations (tracking `target_scope`: `coordinator` \| `parent_coordinator` \| `orchestrator` per `ADR-0012`) and pending approvals (e.g., Evaluator proposals). |
| `local_traces` | `span_id` | Local OpenTelemetry-compatible spans and events tagged by `bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`, with nullable metric columns (`latency_ms`, `input_tokens`, `output_tokens`, `cost_usd` — `NULL` = `unknown` per `CONV-02`). Drives local Evaluation (`AT-09`). |
| `side_effect_idempotency` | `idempotency_key` | Durable ledger preventing unsafe replay of external side effects (git pushes, remote calls, destructive commands) during crash recovery (`CON-07`, `ADR-0006`). |

---

## 4. Atomic Transaction Contracts

### 4.1 Step Transition + Durable Outbox Commit (`CON-07`)

Every workflow transition executes inside **one** `BEGIN IMMEDIATE ... COMMIT` transaction on the serialized writer connection:

1. Verify expected current state in `bundle_runs` / `step_executions` (preventing stale/duplicate transitions).
2. If traversing a guarded cycle edge, atomically increment `step_cycle_counters.iterations` and verify `iterations <= max_iterations` (routing to `on_exhausted` if exceeded).
3. Update `step_executions` (old step outcome + next step `queued`/`running`) and `bundle_runs.status`.
4. Append an immutable row to `checkpoints` with incremented `seq`.
5. Insert any outbound `delegation`, `clarification`, `escalation`, `response`, or `cancellation` envelopes into `durable_messages` (`delivery_status = 'queued'`).
6. Commit transaction (`fsync` via `synchronous = FULL`), **then** notify the socket dispatcher to push queued outbox rows and `event.bundle_graph.updated`.

### 4.2 Atomic Artifact Write-Then-Rename (`ADR-0014`)

1. Write artifact bytes to `<data_dir>/runs/<run_id>/artifacts/.tmp/<artifact_id>.tmp` while streaming SHA-256 digest and byte count.
2. Call `fsync()` on the temporary file.
3. Atomically `rename()` into `<data_dir>/runs/<run_id>/artifacts/<artifact_name>` and `fsync()` the parent directory.
4. Insert the verified `(artifact_id, relative_path, sha256, size_bytes)` row into `artifacts` inside a DB transaction.
5. On startup recovery, remove any orphaned `.tmp/*.tmp` files not referenced in `artifacts`.

### 4.3 Daemon Restart & Crash Recovery Sequence (`AT-03`)

On startup (after migrations succeed):

1. Query `agent_instances` where `status = 'running'` and reconcile each `pid` against live OS processes (re-attaching if still alive or marking `crashed` and revoking `seat_token_sha256` if dead).
2. Query `durable_messages` where `delivery_status IN ('queued', 'delivered')` and `acked_at IS NULL`; re-enqueue into the outbox dispatcher (deduplicated by `message_id`).
3. Query `bundle_runs` where `status IN ('queued', 'running', 'waiting')` and load their latest `checkpoints` + `step_executions` + `step_cycle_counters` + `approvals_and_escalations`.
4. Never blindly replay external side effects: consult `side_effect_idempotency` before executing any step side effect with an `idempotency_key`.
5. Restore Orchestrator session context and resume active steps; keep `waiting` runs blocked until their pending escalation/approval response arrives.

---

## 5. Forward-Only Schema Migration Protocol (`ADR-0014`)

1. Migrations live as immutable numbered SQL files (`0001_initial.sql`, `0002_<slug>.sql`, ...). Downward migrations are **not** used.
2. On daemon startup, before accepting socket connections:
   - Check `schema_migrations` for pending versions.
   - If pending migrations exist and `lattice.db` already exists, create a consistent backup via SQLite `VACUUM INTO '<data_dir>/state/backups/lattice-v<current>-<utc_ts>.db'` (mode `0600`).
   - Apply each pending migration inside its own transaction and record `(version, name, checksum_sha256, applied_at)` in `schema_migrations`.
   - If any migration fails, roll back immediately, leave the pre-migration backup intact, log the exact error, and exit non-zero (never start with a half-migrated schema).
3. Verify checksums of already-applied migrations on every startup to catch accidental tampering.
