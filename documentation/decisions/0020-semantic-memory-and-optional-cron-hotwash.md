---
status: accepted
date: 2026-12-11
decision-makers: [Project Owner]
source: [User decision on OQ-10, ADR-0007, ADR-0014, ADR-0017]
---

# ADR-0020: Local-First Hybrid Semantic Memory and Optional Cron Hotwash Runs

## Context and Problem Statement

Stage 7 (`ADR-0009`) left `OQ-10` open: how Lattice should store, retrieve, retain, and consolidate optional long-term Semantic Memory, and how scheduled post-mortem/hotwash runs should operate safely without violating local-first autonomy (`CON-01`, `CON-10`, `AT-08`) or `SEC-03` mutation guardrails.

## Decision Outcome

1. **Local-First 3-Form Long-Term Memory (`OQ-10` resolved, aligned with `08_crosscutting_concepts.md §8.7`):**
   - Persist derived memories in SQLite (`schema v2`: `semantic_memories` + `semantic_memories_fts` FTS5 virtual table) behind the `MemoryStore` trait (`lattice-storage`).
   - Support three explicit scopes (`global`, `bundle`, `repo`) and the **three canonical memory forms**:
     - `episodic`: timestamped run events, failures, review rejections, escalations, and completed-run summaries (14-day recency half-life; consolidated by Hotwash).
     - `semantic`: timeless facts about repositories, architecture, endpoints, contracts, and preferences (90-day recency half-life; `+0.08` recall boost).
     - `procedural`: repeatable operational rules, workflow conventions, and process heuristics (180-day recency half-life; `+0.15` recall boost).
   - Deduplicated by `(scope, scope_key, LOWER(title))`, with hybrid FTS5 BM25 + optional cosine similarity + importance + per-kind recency decay + pinned boost. Recalled memories are injected into worker prompts grouped under `[PROCEDURAL]`, `[SEMANTIC]`, and `[EPISODIC]`.
   - Retention defaults to 90 days (`memory_retention_days`, configurable to `30`/`90`/`365`/`forever`), with `pinned` memories exempt from pruning.
   - **Strictly opt-in (`CON-10` / `AT-08`):** `semantic_memory_enabled` defaults to `false`; disabling it cleanly bypasses all auto-recall and notable-event capture without impacting bundle execution or recovery.
2. **Optional Configurable Cron Scheduler & Grounded Process-Improvement Hotwash Bundle:**
   - Persist durable 5-field UTC cron schedules in SQLite (`cron_schedules`) evaluated by a daemon background loop that remains **strictly dormant when `cron_scheduler_enabled == false` (default)**.
   - Ship `bundles/hotwash-postmortem.bundle.yaml` (`lattice.hotwash@1.0.0`) as a strictly read-only native Agent Bundle that runs a 3-part grounded loop:
     1. Audits recent bundle runs, metrics, traces, **actual persisted run artifacts/findings**, and `episodic` memories;
     2. Consolidates raw `episodic` observations into durable `semantic` facts and `procedural` rules with provenance;
     3. Recommends concrete **process and bundle improvements** (prompt/role tuning, model/effort optimization, new/updated bundle steps) grounded in prior bundle usage into the user's `[Inbox]` via `approval.create` (validated by `SEC-03` guardrails — never auto-applied).

## Links

* Resolves: `OQ-10`
* Related: [ADR-0007](./0007-optional-memory-telemetry-and-evaluation.md), [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md), [ADR-0017](./0017-telemetry-and-evaluation-guardrails.md)
