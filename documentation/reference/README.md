# Technical Reference (Diátaxis — Reference)

This directory holds **authoritative technical specifications** for Lattice's contracts, schemas, wire protocols, and CLI interfaces. Files here are written strictly as accurate, concise factual reference — no tutorials or design rationale (rationale belongs in [`../decisions/`](../decisions/) and [`../architecture/`](../architecture/)).

Because Lattice is currently at **v0.1 (pre-implementation)**, specifications are authored here as the corresponding open questions (`OQ-*`) are resolved.

## Reference Specifications

| Document | Scope | Prerequisite Open Question(s) | Status |
| --- | --- | --- | --- |
| [`agent-bundle-schema.md`](./agent-bundle-schema.md) (+ [`schemas/agent-bundle.v1.schema.json`](./schemas/agent-bundle.v1.schema.json)) | YAML 1.2 + strict JSON Schema ([ADR-0010](../decisions/0010-agent-bundle-format.md), [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)) for Agent Bundles, step contracts, parallel fan-out, cycle guards, nested bindings, and TUI graph rendering | `OQ-05`, `OQ-06` resolved | **Draft v1 (Active)** |
| [`socket-api.md`](./socket-api.md) (+ [`schemas/socket-message.v1.schema.json`](./schemas/socket-message.v1.schema.json)) | Local Unix socket wire framing (`control.sock` JSON-RPC 2.0 NDJSON + `pty.sock` binary frames), defense-in-depth auth, A2A-aligned durable message envelope, method catalog ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)) | `OQ-03`, `OQ-04` resolved | **Draft v1 (Active)** |
| [`storage-schema.md`](./storage-schema.md) (+ [`schemas/storage.v1.sqlite.sql`](./schemas/storage.v1.sqlite.sql)) | Relational + durable outbox contract targeting SQLite WAL (`synchronous=FULL`) + FTS5 transcript search, per-run artifact dirs, forward-only migrations with backup ([ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md)) | `OQ-07` resolved (`ADR-0008` spike pending) | **Draft v1 (Active)** |
| [`adapter-contract.md`](./adapter-contract.md) (+ [`schemas/adapter-contract.v1.schema.json`](./schemas/adapter-contract.v1.schema.json)) | Dual-mode Harness Adapter contract (`interactive_pty` + `structured_stream`), capability matrix, normalized transcripts, cross-harness Swap Handoff Packet (`AT-04`), v1 Codex -> OpenCode mapping ([ADR-0015](../decisions/0015-harness-adapter-contract-and-swap-fidelity.md)) | `OQ-02` verified via Spike C (interactive PTY hooks in Stage 2) | **Draft v1 (Active)** |
| [`configuration.md`](./configuration.md) (+ [`schemas/global-config.v1.schema.json`](./schemas/global-config.v1.schema.json)) | Global `config.yaml` schema, Git worktree non-destructive handoff, container-free Linux/macOS OS sandboxing, typed secret refs & redaction ([ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md)) | `OQ-08` resolved | **Draft v1 (Active)** |
| [`telemetry-and-eval.md`](./telemetry-and-eval.md) (+ [`schemas/evaluation-policy.v1.schema.json`](./schemas/evaluation-policy.v1.schema.json)) | Local OpenTelemetry span/tag taxonomy (`bundle_id`, `bundle_version`), baseline replay non-regression gate, and tiered `SEC-03` Evaluator guardrails ([ADR-0017](../decisions/0017-telemetry-and-evaluation-guardrails.md)) | `OQ-11` resolved | **Draft v1 (Active)** |
| [`cli-and-tui.md`](./cli-and-tui.md) | Daemon (`lattice daemon`) & client (`lattice`) CLI flags, subcommands, TUI split-pane layout, live Bundle Graph view (`AT-10`), and keybindings ([ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md)) | `OQ-01` resolved | **Draft v1 (Active)** |
| [`web-bridge.md`](./web-bridge.md) | Optional Web UI / host HTTP/WebSocket surface on port 3478 ([ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md)) | [ADR-0021](../decisions/0021-optional-web-bridge.md) | **Draft v1 (Active)** |

## Machine-Readable Schemas & Validated Examples

- [`schemas/agent-bundle.v1.schema.json`](./schemas/agent-bundle.v1.schema.json) — JSON Schema Draft 2020-12 for Agent Bundle v1 YAML files.
- [`schemas/socket-message.v1.schema.json`](./schemas/socket-message.v1.schema.json) — JSON Schema Draft 2020-12 for JSON-RPC 2.0 wire frames and A2A-aligned durable mailbox envelopes.
- [`schemas/storage.v1.sqlite.sql`](./schemas/storage.v1.sqlite.sql) — Runnable SQLite v1 DDL (`0001_initial`) including WAL pragmas, 14 tables, outbox indexes, and FTS5 triggers.
- [`schemas/adapter-contract.v1.schema.json`](./schemas/adapter-contract.v1.schema.json) — JSON Schema Draft 2020-12 for adapter capability declarations, normalized transcript entries, and cross-harness Swap Handoff Packets.
- [`schemas/global-config.v1.schema.json`](./schemas/global-config.v1.schema.json) — JSON Schema Draft 2020-12 for global `config.yaml` enforcing typed secret refs and safety invariants.
- [`schemas/evaluation-policy.v1.schema.json`](./schemas/evaluation-policy.v1.schema.json) — JSON Schema Draft 2020-12 for native Evaluation policies enforcing replay gates and `SEC-03` guardrails.
- [`examples/single-agent.bundle.yaml`](./examples/single-agent.bundle.yaml) — Minimal single-agent bundle (`AT-01`).
- [`examples/coding.bundle.yaml`](./examples/coding.bundle.yaml) — Planner / Coder / Reviewer bundle with bounded rejection loop (`AT-01`, `AT-06`).
- [`examples/parallel-coding.bundle.yaml`](./examples/parallel-coding.bundle.yaml) — Concurrent isolated-worktree `parallel` fan-out + Nested Agent Bundle (`AT-05`, `AT-10`).
- [`examples/socket-messages.v1.json`](./examples/socket-messages.v1.json) — Validated JSON-RPC 2.0 and durable mailbox wire examples (`auth.hello`, `bundle.start`, `mailbox.send`, `adapter.hook.event`, `event.bundle_graph.updated`).
- [`examples/adapter-contract.v1.json`](./examples/adapter-contract.v1.json) — Validated capability declarations (`codex`, `opencode`), normalized transcript entries, and a `codex -> opencode` Swap Handoff Packet (`AT-04`).
- [`examples/config.v1.yaml`](./examples/config.v1.yaml) — Validated local-first v1 `config.yaml` example (Codex + OpenCode, post-v1 Stage 7 opt-in modules disabled).
- [`examples/evaluation-policy.v1.yaml`](./examples/evaluation-policy.v1.yaml) — Validated `EvaluationPolicy` example with replay fixtures and tiered `SEC-03` guardrails.

## Validation Spike Reports

- [`spikes/spike-a-terminal-validation.md`](./spikes/spike-a-terminal-validation.md) — Empirical `OQ-01` audit (`libghostty-vt` vs. `alacritty_terminal 0.26.0` vs. `vt100 0.18.1` + `portable-pty 0.9.0` + `ratatui 0.30.2`).
- [`spikes/spike-b-daemon-foundation.md`](./spikes/spike-b-daemon-foundation.md) — Empirical Stage 1 Rust daemon validation (`tokio 1.54.1` Unix socket + `SO_PEERCRED`, `rusqlite 0.44.0` bundled SQLite WAL/FTS5 outbox + crash recovery, `serde-saphyr 3.0.0` YAML 1.2 + `jsonschema 0.65.0` Draft 2020-12).
- [`spikes/spike-c-adapter-validation.md`](./spikes/spike-c-adapter-validation.md) — Live `OQ-02` / `AT-04` validation of `codex-cli 0.175.0` & `opencode v2.0.21` JSON streams, native session resume, metric quirks, and end-to-end `codex -> opencode` Seat swap.
