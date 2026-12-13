# Harness Adapter Contract Reference (v1)

**Status:** Draft v1 (Structured Stream, Native Resume & Live `AT-04` Swap Verified via Spike C; Interactive PTY Hook Wiring Pending Stage 2 Implementation)  
**Protocol Version:** `lattice.adapter/v1` (over [`socket-api.md`](./socket-api.md) `lattice.ipc/v1`)  
**Machine-Readable Schema:** [`schemas/adapter-contract.v1.schema.json`](./schemas/adapter-contract.v1.schema.json) (JSON Schema Draft 2020-12)  
**Governing ADRs:** [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md), [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md), [ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md), [ADR-0015](../decisions/0015-harness-adapter-contract-and-swap-fidelity.md)

---

## 1. Packaging, Discovery & Spawn Environment

Per [ADR-0015](../decisions/0015-harness-adapter-contract-and-swap-fidelity.md), Lattice supports two adapter packaging forms over one identical contract:

1. **First-Party Built-In Adapters (v1 priority per `ADR-0009`):** **`codex`** (first) and **`opencode`** (second) ship built into the Lattice daemon. *(Claude Code is deferred for initial prototyping; its adapter will implement this same contract.)*
2. **External Adapter Plugins:** Any future or custom harness may be registered as a standalone executable (e.g., `lattice-adapter-<name>`) in global configuration. When spawned by the daemon, it authenticates over `control.sock` (`role: "adapter"`) using the exact same `adapter.*` and `mailbox.*` JSON-RPC 2.0 methods.

### Spawn Environment Contract (`SEC-04`)

When the daemon launches an Agent Instance inside a Seat, it injects **only** Seat-scoped runtime variables:

| Environment Variable | Value | Notes |
| --- | --- | --- |
| `LATTICE_CONTROL_SOCKET` | Path to `control.sock` | Scoped to authenticated `adapter` role only. |
| `LATTICE_RUN_ID` | Active `run_id` | Pinned Bundle Run identifier. |
| `LATTICE_SEAT_ID` | Logical `seat_id` | Stable across restarts and harness swaps (`CON-08`). |
| `LATTICE_INSTANCE_ID` | Ephemeral `instance_id` | Unique to this OS process invocation. |
| `LATTICE_SEAT_TOKEN` | Daemon-issued ephemeral bearer token | Scoped strictly to `(run_id, seat_id, instance_id)`; revoked immediately on exit or swap (`ADR-0013`). |
| `LATTICE_ARTIFACTS_DIR` | `<data_dir>/runs/<run_id>/artifacts` | Writable per-run artifact directory. |
| `LATTICE_WORKTREE_DIR` | Managed Git worktree or read-only workspace path | Omitted when step `workspace.mode == none`. |

**Mandatory Environment Scrubbing (`SEC-04`):** The daemon **must never** expose `control.token`, other Seats' tokens, or undeclared credentials inside the spawned harness environment. Only credentials explicitly listed in `roles.<role_id>.permissions.credentials` are injected.

---

## 2. Dual-Mode Execution (`interactive_pty` vs. `structured_stream`)

Every Harness Adapter declares which execution modes it supports in `adapter.register_capabilities`:

| Mode | Default? | How the Harness Runs | Structured Event Source | Seat Pane UX |
| --- | --- | --- | --- | --- |
| **`interactive_pty`** | **Yes (default)** | Runs the harness's interactive CLI/TUI inside a daemon-owned PTY (`system_architecture.pdf` §7). | Native lifecycle hooks, plugins, local session/rollout event sidecar, or local harness API pushing to `adapter.hook.event` & `adapter.transcript.append`. | Live interactive terminal pane streamed over `pty.sock` (`SCREEN_SNAPSHOT`/`SCREEN_DIFF` or `raw_pty`); user can inspect or attach directly. |
| **`structured_stream`** | Optional (selectable per role/step) | Runs non-interactive structured CLI invocation (e.g., `codex exec --json`, `opencode run --format json`) inside a managed PTY/pipe. | Parses native structured JSONL stdout/API events directly into `adapter.hook.event` and `adapter.transcript.append`. | Formatted readable event stream rendered in the Seat pane; zero screen-scraping needed. |

### Authoritative vs. Non-Authoritative Signal Boundary (`CON-02`, `CON-09`)

- **Authoritative transitions (`adapter.hook.event`):** Only explicit native lifecycle events (`started`, `progress`, `waiting_input`, `clarification`, `completed`, `failed`, `exited`) and durable mailbox messages (`mailbox.send`) may drive Execution Engine state transitions.
- **Display fallback only (`adapter.display_status`):** Terminal screen inspection (e.g., spinner or prompt detection) may report non-authoritative visual hints (`thinking`, `idle`, `awaiting_confirm`) for TUI indicators, **never** step completion, validation pass/fail, or transition triggers.

---

## 3. Adapter Lifecycle & Capability Contract

Every adapter follows a 6-phase lifecycle:

1. **Authenticate:** Connect to `control.sock`, send `auth.hello` (`role: "adapter"`, `seat_id`, `seat_token`).
2. **Declare Capabilities:** Send `adapter.register_capabilities` matching `$defs.adapter_capabilities` in [`adapter-contract.v1.schema.json`](./schemas/adapter-contract.v1.schema.json):
   - `harness`, `adapter_version`, `cli_version` (detected at launch)
   - `supported_modes`: array of `interactive_pty` | `structured_stream`
   - `native_hooks`: boolean (explicit lifecycle hooks/plugin callbacks available)
   - `streaming_transcripts`: boolean (emits normalized turns as they arrive vs. end-of-turn only)
   - `native_session_resume`: boolean (supports resuming its own `native_session_id` after crash/restart)
   - `structured_input_delivery`: `api_queue` | `pty_injection` | `stdin_json` (how mailbox `response`/`delegation` turns are delivered to a running harness)
   - `metrics`: `{ latency: boolean, tokens: boolean, cost: boolean }` — any `false` metric **must** be emitted as `null` (`unknown`) in events/traces (`CONV-02`).
   - `sandbox_passthrough`: boolean (whether the harness exposes native sandbox flags that layer alongside Lattice OS permissions)
3. **Receive Task / Mailbox:** Subscribe via `mailbox.subscribe` (or poll via `mailbox.poll`), receive the initial `delegation` (or `SwapHandoffPacket`), and send `mailbox.ack` once durably accepted.
4. **Stream Execution:** Continuously emit `adapter.transcript.append` as normalized turns arrive (`CON-07`) and `adapter.hook.event` on lifecycle transitions (`started`, `progress`, `waiting_input`, `clarification`, `completed`, `failed`).
5. **Handle Interruptions / Responses:** When the Seat receives a `response` (after clarification/escalation) or `cancellation` message in its durable mailbox, deliver the response via `structured_input_delivery` or initiate graceful shutdown (`SIGTERM` -> grace timeout -> `SIGKILL`), emitting a final `exited` event with `exit_code`.
6. **Terminate & Revoke:** On exit or swap, the daemon marks `agent_instances.status` (`exited` | `crashed` | `terminated` | `swapped`) and revokes `seat_token_sha256`.

---

## 4. Normalized Transcript Schema

All adapters normalize harness-specific outputs into `$defs.normalized_transcript_entry` (stored in `transcript_entries` and indexed in FTS5 per [`storage-schema.md`](./storage-schema.md)):

| Field | Type | Description |
| --- | --- | --- |
| `seat_id` | String | Target logical Seat ID. |
| `instance_id` | String | Emitting Agent Instance ID. |
| `seq` | Integer (>= 1) | Monotonic per-Seat sequence number assigned/enforced by the daemon. |
| `role` | Enum | `system` \| `user` \| `assistant` \| `tool` \| `event`. |
| `event_kind` | Enum | `prompt` \| `assistant_message` \| `tool_call` \| `tool_result` \| `reasoning_summary` \| `artifact_created` \| `handoff_swap` \| `lifecycle`. |
| `content_text` | String | Concise plain-text representation indexed by FTS5 for always-on keyword search (`CON-10`) and used in cross-harness swap reconstruction. |
| `structured` | Object | Optional typed metadata (`tool_name`, `native_turn_id`, `artifact_ids`, `exit_code`, `fidelity_tier`). Large raw tool outputs must be stored as artifacts rather than bloating transcript rows. |
| `metrics` | Object (optional) | `{ latency_ms, input_tokens, output_tokens, cost_usd }` — unavailable values **must** be `null` (`CONV-02`). |
| `timestamp` | RFC 3339 UTC | Capture timestamp. |

---

## 5. Cross-Harness Seat Swap & Handoff Packet (`AT-04`)

When a Seat restarts with the same harness or swaps to a different harness (e.g., `codex` -> `opencode`), the daemon records an explicit **`fidelity_tier`** on both the new `agent_instances` record and a `handoff_swap` transcript entry:

| `fidelity_tier` | When Used | Context Guaranteed |
| --- | --- | --- |
| **`native_resume`** | Same harness + `native_session_resume == true` + valid `native_session_id` | Harness resumes its native session state directly plus any newly arrived unacked durable mailbox messages. |
| **`reconstructed_history`** | Cross-harness swap (e.g., `codex` -> `opencode`) or missing native session when full recent turns fit within budget | Deterministic **Swap Handoff Packet** containing active step contract, bounded recent normalized transcript turns, pending mailbox messages, artifact references, and Git worktree state. No mandatory LLM call (`CON-04`). |
| **`summary_only`** | Cross-harness swap where transcript exceeds configured token/char budget and older turns are condensed or omitted | Same Swap Handoff Packet with `truncated: true`, explicit `omitted_turn_count`, and pointer to full persisted transcript via artifact/query. |

### Swap Sequence (Atomic & Crash-Safe)

1. Mark Seat `status = 'swapping'` and send `cancellation` to outgoing Agent Instance `A1`.
2. Wait for `A1` exit (or escalate `SIGTERM` -> `SIGKILL`), flush final transcript chunks, and **revoke `A1`'s `seat_token`** (`ADR-0013`).
3. Build `$defs.swap_handoff_packet` deterministically from `step_executions`, recent `transcript_entries` (bounded by `max_turns` & `max_chars`), unacknowledged `durable_messages`, `artifacts`, and live Git worktree status (`branch`, `head_sha`, `dirty_files`, optional `diff_artifact_id`).
4. Persist a `handoff_swap` entry in `transcript_entries` recording `from_harness`, `to_harness`, `fidelity_tier`, `included_turns`, and `omitted_turns`.
5. Spawn incoming Agent Instance `A2` with a fresh `seat_token`, inject the Swap Handoff Packet as its opening delegation, and update Seat `current_instance_id`, `current_harness`, and `status = 'running'`.

---

## 6. First-Party Harness Mapping (v1: Codex -> OpenCode)

Per `CONV-01`, the table below incorporates empirical findings verified live in **Spike C** ([`spikes/spike-c-adapter-validation.md`](./spikes/spike-c-adapter-validation.md)) on 2026-12-10 and marks remaining Stage 2 interactive-PTY hook work explicitly:

| Harness | Verified Binary | Empirically Verified Behavior (Spike C) | Stage 2 Implementation Notes & Remaining Checks |
| --- | --- | --- | --- |
| **Codex** *(v1 #1)* | `codex-cli 0.175.0` | `hooks` is `stable = true` (`hooks.json`); `codex exec --json` streams `thread.started` / `turn.started` / `item.completed` / `turn.completed`; `codex exec resume <thread_id> --json` preserves session memory (`native_resume`); `usage` tokens are **cumulative per thread** (must diff turns); **`cost_usd` is omitted (`null`)**; non-fatal startup warnings arrive as `item.completed(type=error)` before `turn.started`. | Wire interactive PTY `hooks.json` callbacks + `codex queue --thread` / `codex app-server --listen unix://` delivery and measure rollout JSONL flush bounds. |
| **OpenCode** *(v1 #2)* | `opencode v2.0.21` | `opencode run --standalone --format json` streams `step_start` / `text` / `step_finish` (`sessionID`, `cost`, `tokens` with cache read/write); `--session <id>` preserves session memory (`native_resume`); **quirk:** stdout may exit `0` after `text` without flushing `step_finish` — `opencode session export <id>` holds authoritative `cost`/`tokens`/`outcome`. Live `codex -> opencode` `AT-04` swap passed. | Reconcile missing `step_finish` via `opencode session export` (or `opencode serve` API); wire interactive PTY `opencode plugin` lifecycle hooks. |
| **Claude Code** *(Deferred)* | Deferred (`ADR-0009`) | Out of v1 prototype scope; will implement this exact contract post-v1. | N/A until prioritized. |

---

## 7. Stall Watchdogs & Crash Handling (`CON-04`, `AT-03`)

- The daemon runs periodic **computational watchdogs** (zero LLM inference) monitoring OS process liveness (`pid`), PTY output timestamps, `adapter.hook.event` heartbeats, and `adapter.transcript.append` timestamps.
- When an Agent Instance exits unexpectedly without emitting `completed` or `failed`, the daemon records `agent_instances.status = 'crashed'`, revokes its `seat_token`, checkpoints state, and wakes the run's retry/failure handler (or dormant Coordinator if configured).

---

## 8. Validated Schema & Examples

- [`schemas/adapter-contract.v1.schema.json`](./schemas/adapter-contract.v1.schema.json) — Draft 2020-12 JSON Schema for `adapter_capabilities`, `normalized_transcript_entry`, and `swap_handoff_packet`.
- [`examples/adapter-contract.v1.json`](./examples/adapter-contract.v1.json) — Validated examples of Codex/OpenCode capability declarations, normalized transcript entries, and a `codex -> opencode` Swap Handoff Packet (`AT-04`).
