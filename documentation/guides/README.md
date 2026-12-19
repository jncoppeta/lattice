# Engineering & Agent Guides (Diátaxis — How-To)

This directory holds **task-oriented playbooks** for human engineers and future coding agents using, extending, or modifying Lattice.

## Available Guides

| Guide | What It Covers | Status |
| --- | --- | --- |
| [`quickstart-mvp.md`](quickstart-mvp.md) | Building, running `lattice daemon`, launching the detachable Ratatui TUI (`lattice`), trying mock & real `codex`/`opencode` Agent Bundles, escalations, harness swaps, worktrees, and local evaluation | **Ready (v1 MVP)** |
| [`web-bridge.md`](web-bridge.md) | Running the SvelteKit Web UI against the bundled `lattice` daemon, and reaching another computer with `lattice tailcat serve` / `lattice host start` | **Ready** |

## Planned Modification Playbooks

| Planned Guide | What It Teaches Future Agents / Maintainers | Target Phase | Status |
| --- | --- | --- | --- |
| `add-harness-adapter.md` | Implementing a new harness adapter (hooks, transcript streaming, capability reporting, swap test `AT-04`) | Phase 2–3 | Planned |
| `author-agent-bundle.md` | Writing, versioning, validating, and registering single-agent, multi-agent, and nested Agent Bundles | Phase 3–4 | Planned |
| `add-step-validator.md` | Adding deterministic or reasoning validation checks to step handoff contracts | Phase 4 | Planned |
| `modify-storage-schema.md` | Writing forward-safe DB migrations while preserving crash recovery and durable outbox invariants | Phase 1+ | Planned |
| `add-memory-or-backup-backend.md` | Implementing an opt-in semantic memory provider or remote backup backend behind the core traits while passing `AT-08` | Phase 7 | Planned |
| `run-acceptance-suite.md` | Running and extending the end-to-end acceptance tests (`AT-01`–`AT-10`) | Phase 1+ | Planned |
