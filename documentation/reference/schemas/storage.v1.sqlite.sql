-- Lattice Durable State Schema v1 (Proposed SQLite WAL Binding)
-- Migration: 0001_initial
-- Governing ADRs: ADR-0006, ADR-0008 (proposed SQLite), ADR-0012, ADR-0013, ADR-0014

PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

-- 1. Forward-only migration ledger
CREATE TABLE IF NOT EXISTS schema_migrations (
    version          INTEGER PRIMARY KEY,
    name             TEXT    NOT NULL,
    checksum_sha256  TEXT    NOT NULL,
    applied_at       TEXT    NOT NULL
);

-- 2. Immutable registered Agent Bundles (CON-06, AT-07)
CREATE TABLE IF NOT EXISTS agent_bundles (
    bundle_id           TEXT NOT NULL,
    version             TEXT NOT NULL,
    name                TEXT NOT NULL,
    description         TEXT NOT NULL,
    invocation_criteria TEXT NOT NULL,
    tags_json           TEXT NOT NULL DEFAULT '[]',
    source_yaml         TEXT NOT NULL,
    canonical_json      TEXT NOT NULL,
    content_sha256      TEXT NOT NULL,
    created_at          TEXT NOT NULL,
    PRIMARY KEY (bundle_id, version)
);

-- 3. Bundle Runs (pinned to immutable bundle version; supports nested runs per ADR-0012)
CREATE TABLE IF NOT EXISTS bundle_runs (
    run_id          TEXT PRIMARY KEY,
    bundle_id       TEXT NOT NULL,
    bundle_version  TEXT NOT NULL,
    parent_run_id   TEXT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    parent_step_id  TEXT NULL,
    status          TEXT NOT NULL CHECK (status IN (
                        'queued', 'running', 'waiting', 'completed', 'failed', 'cancelled'
                    )),
    inputs_json     TEXT NOT NULL DEFAULT '{}',
    outputs_json    TEXT NULL,
    error_json      TEXT NULL,
    created_at      TEXT NOT NULL,
    started_at      TEXT NULL,
    ended_at        TEXT NULL,
    updated_at      TEXT NOT NULL,
    FOREIGN KEY (bundle_id, bundle_version) REFERENCES agent_bundles(bundle_id, version) ON DELETE RESTRICT
);

CREATE INDEX IF NOT EXISTS idx_bundle_runs_status ON bundle_runs(status);
CREATE INDEX IF NOT EXISTS idx_bundle_runs_parent ON bundle_runs(parent_run_id);

-- 4. Logical Seats (stable identity independent of ephemeral agent processes; CON-08)
CREATE TABLE IF NOT EXISTS seats (
    seat_id              TEXT PRIMARY KEY,
    run_id               TEXT NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    role                 TEXT NOT NULL,
    current_instance_id  TEXT NULL,
    current_harness      TEXT NULL,
    worktree_path        TEXT NULL,
    status               TEXT NOT NULL CHECK (status IN (
                             'idle', 'running', 'waiting', 'exited', 'swapping', 'failed'
                         )),
    display_status       TEXT NULL, -- Non-authoritative fallback indicator only (CON-09)
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_seats_run ON seats(run_id);

-- 5. Replaceable Agent Instances occupying a Seat (stores token SHA-256 hash only; SEC-04)
CREATE TABLE IF NOT EXISTS agent_instances (
    instance_id        TEXT PRIMARY KEY,
    seat_id            TEXT NOT NULL REFERENCES seats(seat_id) ON DELETE RESTRICT,
    harness            TEXT NOT NULL,
    model              TEXT NULL,
    native_session_id  TEXT NULL,
    pid                INTEGER NULL,
    seat_token_sha256  TEXT NOT NULL,
    token_revoked_at   TEXT NULL,
    capabilities_json  TEXT NOT NULL DEFAULT '{}',
    status             TEXT NOT NULL CHECK (status IN (
                           'starting', 'running', 'exited', 'crashed', 'terminated', 'swapped'
                       )),
    exit_code          INTEGER NULL,
    started_at         TEXT NOT NULL,
    ended_at           TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_instances_seat ON agent_instances(seat_id);
CREATE INDEX IF NOT EXISTS idx_agent_instances_status ON agent_instances(status);

-- 6. Live Step & Parallel Branch Executions (backs TUI Bundle Graph AT-10)
CREATE TABLE IF NOT EXISTS step_executions (
    run_id          TEXT    NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    step_id         TEXT    NOT NULL,
    branch_id       TEXT    NOT NULL DEFAULT '',
    kind            TEXT    NOT NULL CHECK (kind IN ('agent', 'bundle', 'parallel')),
    status          TEXT    NOT NULL CHECK (status IN (
                        'pending', 'queued', 'running', 'waiting', 'passed', 'rejected', 'failed', 'cancelled'
                    )),
    seat_id         TEXT    NULL REFERENCES seats(seat_id) ON DELETE RESTRICT,
    child_run_id    TEXT    NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    attempt_count   INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    worktree_path   TEXT    NULL,
    outputs_json    TEXT    NULL,
    last_error_json TEXT    NULL,
    started_at      TEXT    NULL,
    ended_at        TEXT    NULL,
    updated_at      TEXT    NOT NULL,
    PRIMARY KEY (run_id, step_id, branch_id)
);

CREATE INDEX IF NOT EXISTS idx_step_executions_status ON step_executions(run_id, status);

-- 7. Deterministic Runtime-Owned Cycle Counters (ADR-0012 mandatory cycle guards)
CREATE TABLE IF NOT EXISTS step_cycle_counters (
    run_id          TEXT    NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    source_step_id  TEXT    NOT NULL,
    trigger         TEXT    NOT NULL CHECK (trigger IN ('on_pass', 'on_reject', 'on_failure')),
    target_step_id  TEXT    NOT NULL,
    iterations      INTEGER NOT NULL DEFAULT 0 CHECK (iterations >= 0),
    max_iterations  INTEGER NOT NULL CHECK (max_iterations >= 1),
    on_exhausted    TEXT    NOT NULL,
    updated_at      TEXT    NOT NULL,
    PRIMARY KEY (run_id, source_step_id, trigger, target_step_id)
);

-- 8. Immutable Atomic Checkpoints (CON-07, AT-03)
CREATE TABLE IF NOT EXISTS checkpoints (
    checkpoint_id   TEXT    PRIMARY KEY,
    run_id          TEXT    NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    seq             INTEGER NOT NULL CHECK (seq >= 1),
    current_step_id TEXT    NULL,
    run_status      TEXT    NOT NULL,
    state_json      TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    UNIQUE (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_checkpoints_run_seq ON checkpoints(run_id, seq DESC);

-- 9. Durable Mailboxes & Transactional Outbox (A2A-aligned envelope; ADR-0006, ADR-0013)
CREATE TABLE IF NOT EXISTS durable_messages (
    message_id           TEXT PRIMARY KEY,
    run_id               TEXT NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    correlation_id       TEXT NOT NULL,
    source_seat_id       TEXT NOT NULL,
    destination_seat_id  TEXT NOT NULL,
    type                 TEXT NOT NULL CHECK (type IN (
                             'delegation', 'progress', 'completion', 'failure',
                             'clarification', 'response', 'escalation', 'cancellation'
                         )),
    delivery_status      TEXT NOT NULL CHECK (delivery_status IN (
                             'queued', 'delivered', 'acknowledged', 'dead_letter'
                         )),
    idempotency_key      TEXT NULL,
    parts_json           TEXT NOT NULL,
    artifacts_json       TEXT NOT NULL DEFAULT '[]',
    created_at           TEXT NOT NULL,
    outbox_dispatched_at TEXT NULL,
    acked_at             TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_outbox
    ON durable_messages(delivery_status, created_at)
    WHERE acked_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_messages_dest_seat
    ON durable_messages(destination_seat_id, delivery_status, created_at);
CREATE INDEX IF NOT EXISTS idx_messages_run_corr
    ON durable_messages(run_id, correlation_id);

-- 10. Streaming Normalized Transcript Entries + Always-On FTS5 Keyword Search (CON-10, AT-08)
CREATE TABLE IF NOT EXISTS transcript_entries (
    entry_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id          TEXT    NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    seat_id         TEXT    NOT NULL REFERENCES seats(seat_id) ON DELETE RESTRICT,
    instance_id     TEXT    NULL REFERENCES agent_instances(instance_id) ON DELETE RESTRICT,
    seq             INTEGER NOT NULL CHECK (seq >= 1),
    role            TEXT    NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool', 'event')),
    content_text    TEXT    NOT NULL,
    structured_json TEXT    NOT NULL DEFAULT '{}',
    created_at      TEXT    NOT NULL,
    UNIQUE (seat_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_transcript_run_seat ON transcript_entries(run_id, seat_id, seq);

CREATE VIRTUAL TABLE IF NOT EXISTS transcript_entries_fts USING fts5(
    content_text,
    content='transcript_entries',
    content_rowid='entry_id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS trg_transcript_ai AFTER INSERT ON transcript_entries BEGIN
    INSERT INTO transcript_entries_fts(rowid, content_text)
    VALUES (new.entry_id, new.content_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_transcript_ad AFTER DELETE ON transcript_entries BEGIN
    INSERT INTO transcript_entries_fts(transcript_entries_fts, rowid, content_text)
    VALUES ('delete', old.entry_id, old.content_text);
END;

CREATE TRIGGER IF NOT EXISTS trg_transcript_au AFTER UPDATE OF content_text ON transcript_entries BEGIN
    INSERT INTO transcript_entries_fts(transcript_entries_fts, rowid, content_text)
    VALUES ('delete', old.entry_id, old.content_text);
    INSERT INTO transcript_entries_fts(rowid, content_text)
    VALUES (new.entry_id, new.content_text);
END;

-- 11. Per-Run Filesystem Artifact Index (runs/<run_id>/artifacts/<name>; ADR-0014)
CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id    TEXT    PRIMARY KEY,
    run_id         TEXT    NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    step_id        TEXT    NULL,
    name           TEXT    NOT NULL,
    relative_path  TEXT    NOT NULL,
    mime_type      TEXT    NOT NULL,
    sha256         TEXT    NOT NULL,
    size_bytes     INTEGER NOT NULL CHECK (size_bytes >= 0),
    created_at     TEXT    NOT NULL,
    UNIQUE (run_id, relative_path)
);

CREATE INDEX IF NOT EXISTS idx_artifacts_run ON artifacts(run_id);

-- 12. Durable Approvals & Escalations (supports nested bubbling per ADR-0012)
CREATE TABLE IF NOT EXISTS approvals_and_escalations (
    record_id       TEXT PRIMARY KEY,
    kind            TEXT NOT NULL CHECK (kind IN ('escalation', 'approval')),
    run_id          TEXT NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    step_id         TEXT NULL,
    seat_id         TEXT NULL REFERENCES seats(seat_id) ON DELETE RESTRICT,
    correlation_id  TEXT NOT NULL,
    target_scope    TEXT NOT NULL CHECK (target_scope IN (
                        'coordinator', 'parent_coordinator', 'orchestrator'
                    )),
    status          TEXT NOT NULL CHECK (status IN ('pending', 'resolved', 'rejected', 'cancelled')),
    prompt_json     TEXT NOT NULL,
    resolution_json TEXT NULL,
    created_at      TEXT NOT NULL,
    resolved_at     TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_approvals_pending
    ON approvals_and_escalations(status, target_scope, created_at)
    WHERE status = 'pending';

-- 13. Local OpenTelemetry-Compatible Traces & Events (AT-09; NULL metrics = unknown per CONV-02)
CREATE TABLE IF NOT EXISTS local_traces (
    span_id         TEXT    PRIMARY KEY,
    trace_id        TEXT    NOT NULL,
    parent_span_id  TEXT    NULL,
    bundle_id       TEXT    NULL,
    bundle_version  TEXT    NULL,
    run_id          TEXT    NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    seat_id         TEXT    NULL,
    agent           TEXT    NULL,
    correlation_id  TEXT    NULL,
    kind            TEXT    NOT NULL CHECK (kind IN ('runtime', 'bundle', 'step', 'agent', 'message', 'evaluation')),
    name            TEXT    NOT NULL,
    status          TEXT    NOT NULL CHECK (status IN ('ok', 'error', 'unset')),
    latency_ms      INTEGER NULL CHECK (latency_ms IS NULL OR latency_ms >= 0),
    input_tokens    INTEGER NULL CHECK (input_tokens IS NULL OR input_tokens >= 0),
    output_tokens   INTEGER NULL CHECK (output_tokens IS NULL OR output_tokens >= 0),
    cost_usd        REAL    NULL CHECK (cost_usd IS NULL OR cost_usd >= 0.0),
    attributes_json TEXT    NOT NULL DEFAULT '{}',
    started_at      TEXT    NOT NULL,
    ended_at        TEXT    NULL
);

CREATE INDEX IF NOT EXISTS idx_traces_run ON local_traces(run_id, started_at);
CREATE INDEX IF NOT EXISTS idx_traces_bundle ON local_traces(bundle_id, bundle_version, started_at);
CREATE INDEX IF NOT EXISTS idx_traces_corr ON local_traces(correlation_id);

-- 14. External Side-Effect Idempotency Ledger (CON-07, ADR-0006)
CREATE TABLE IF NOT EXISTS side_effect_idempotency (
    idempotency_key  TEXT PRIMARY KEY,
    run_id           TEXT NOT NULL REFERENCES bundle_runs(run_id) ON DELETE RESTRICT,
    step_id          TEXT NOT NULL,
    effect_kind      TEXT NOT NULL,
    status           TEXT NOT NULL CHECK (status IN ('in_progress', 'completed', 'failed')),
    result_json      TEXT NULL,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_side_effect_run ON side_effect_idempotency(run_id);
