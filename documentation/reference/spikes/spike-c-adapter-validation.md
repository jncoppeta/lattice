# Spike C Report: Live Codex (`0.175.0`) & OpenCode (`2.0.21`) Adapter Validation (`OQ-02` / `AT-04`)

**Date:** 2026-12-10  
**Host Environment:** Linux `x86_64`, `rustc 1.94.1`, `codex-cli 0.175.0`, `opencode v2.0.21`  
**Spike Crate:** [`spikes/spike-c-adapters/`](../../../spikes/spike-c-adapters/Cargo.toml)  
**Evaluated Against:** [ADR-0003](../../decisions/0003-seats-and-replaceable-harnesses.md), [ADR-0009](../../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0015](../../decisions/0015-harness-adapter-contract-and-swap-fidelity.md), [`reference/adapter-contract.md`](../adapter-contract.md)

---

## 1. Live Codex (`codex-cli 0.175.0`) Empirical Findings

| Capability / Behavior | Observed Result | Implementation Requirement for Codex Adapter |
| --- | --- | --- |
| **Native Hooks (`hooks` feature)** | `codex features list` confirmed `hooks` is **`stable = true`**; reads `hooks.json` (`{ "description": "...", "hooks": { ... } }`). | Register explicit Lattice hooks for `interactive_pty` mode (`CON-09`); validate exact hook event payload shapes during Stage 2 implementation. |
| **Structured Stream (`codex exec --json`)** | **PASS:** Emits clean NDJSON: `thread.started` (`thread_id`), `turn.started`, `item.completed` (`item.type == "agent_message" \| "error"`), `turn.completed` (`usage`). | Parse `thread.started` -> `native_session_id`, `item.completed(agent_message)` -> `adapter.transcript.append`, `turn.completed` -> `adapter.hook.event(completed)`. |
| **Non-Fatal Warning Items** | **Caught live:** `item.completed` with `item.type == "error"` fires for non-fatal startup warnings (e.g., unreachable git marketplace or user config warning) **before** `turn.started` while the turn still succeeds (`rc=0`). | **Do not fail the step** on pre-turn `item.completed(type=error)` warnings; log as `event` transcript entries and key failure off turn failure or non-zero exit. |
| **Native Session Resume (`codex exec resume <thread_id> --json`)** | **PASS:** Turn 2 recalled Turn 1's reply (`PONG`) with prompt cache hit (`cached_input_tokens: 25344`). | Confirmed `native_session_resume = true` (`fidelity_tier: native_resume`). |
| **Token & Cost Metrics (`CONV-02`)** | **Caught live:** `turn.completed.usage` reports **cumulative thread totals** (`input_tokens`: 25,424 -> 50,875; `output_tokens`: 6 -> 12) and **omits `cost_usd`**. | Subtract prior turn's cumulative `usage` to record accurate per-turn delta metrics; persist `cost_usd: null` (`metrics.cost = false`). |
| **Structured Input & Server API** | `codex queue --thread <UUID> --message <TEXT> [--resume]` and `codex app-server --listen unix://PATH` verified present in `--help`. | Primary candidates for `interactive_pty` mailbox delivery (`structured_input_delivery: api_queue`). |

---

## 2. Live OpenCode (`opencode v2.0.21`) Empirical Findings

| Capability / Behavior | Observed Result | Implementation Requirement for OpenCode Adapter |
| --- | --- | --- |
| **Structured Stream (`opencode run --standalone --format json`)** | **PASS:** Emits NDJSON: `step_start`, `text` (`part.text`, `time.start`/`end`), and `step_finish` (`reason: "stop"`, `cost`, `tokens: { input, output, reasoning, cache: { read, write } }`), all tagged with `sessionID`. | Parse `sessionID` -> `native_session_id`, `text` -> `adapter.transcript.append`, `step_finish` -> `adapter.hook.event(completed)` with full token & cost metrics. |
| **Missing Trailing `step_finish` Quirk** | **Caught live (twice!):** Both Turn 2 (`--session` resume) and the Spike C swap run exited `rc=0` after emitting `text` **without flushing a trailing `step_finish` line** to stdout. | Treat exit `0` after `text` as turn completion and reconcile authoritative `cost`/`tokens`/`outcome` via **`opencode session export <sessionID>`** (or `opencode serve` API) whenever `step_finish` is absent; emit `null` if still unavailable (`CONV-02`). |
| **Native Session Resume (`--session <sessionID>`)** | **PASS:** Turn 2 recalled Turn 1's reply (`PONG`) cleanly (`export` confirmed `outcome: "succeeded"`, cumulative `cost: 0.3677542`). | Confirmed `native_session_resume = true` (`fidelity_tier: native_resume`). |
| **Plugin / Server / ACP APIs** | `opencode plugin`, `opencode serve --stdio`, `opencode acp`, and `opencode session export/import` verified in CLI. | Use `opencode plugin` / `opencode serve` for `interactive_pty` hook integration and `opencode session export` for reconciliation. |

---

## 3. End-to-End Live Cross-Harness Seat Swap (`AT-04`)

Executed in Rust (`cargo run --release`, 0 warnings) via [`spikes/spike-c-adapters/src/main.rs`](../../../spikes/spike-c-adapters/src/main.rs) validating every record against [`adapter-contract.v1.schema.json`](../schemas/adapter-contract.v1.schema.json):

1. **Turn 1 (`codex-cli 0.175.0`):** Established codeword `ALBATROSS-42` inside Seat `run_spike_c:worker` (`thread_id=01a26147-7fe2-78b1-942c-f3a22d55c569`, `latency=7190ms`, `tokens=(25438, 10)`, `cost=null`). Emitted schema-valid `normalized_transcript_entry`.
2. **Handoff Construction:** Built schema-valid `SwapHandoffPacket` (`from_harness: "codex"`, `to_harness: "opencode"`, `fidelity_tier: "reconstructed_history"`, `native_session_id: null`).
3. **Turn 2 (`opencode v2.0.21`):** Spawned OpenCode in the same Seat receiving **only** the `SwapHandoffPacket`; OpenCode replied **`ALBATROSS-42`** (`session_id=ses_d9eb86881ffey4chXtoqc6LYNG`, `latency=5136ms`). Emitted schema-valid `normalized_transcript_entry`.

---

## 4. Remaining Prototype Work (Deferred to Stage 2 Implementation)

- `structured_stream` mode, native session resume, metric quirks, and cross-harness `SwapHandoffPacket` (`AT-04`) are **empirically verified live** for both Codex `0.175.0` and OpenCode `2.0.21`.
- Interactive PTY hook callback wiring (`hooks.json` in `codex` interactive TUI + `opencode plugin` in `opencode` interactive TUI) will be implemented and tested directly inside Stage 2 once the daemon workspace is scaffolded.
