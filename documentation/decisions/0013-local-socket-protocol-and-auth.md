---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-03 and OQ-04, system_architecture.pdf §6-7 §13]
---

# ADR-0013: Local Socket Protocol, A2A Semantic Alignment, Binary PTY Channel, and Defense-in-Depth Auth

## Context and Problem Statement

Lattice's local socket API (`CON-01`, `CON-08`, `ADR-0001`, `ADR-0003`) is shared by the TUI client, CLI commands, daemon Execution Engine, and Harness Adapters (v1: Codex, then OpenCode) across Linux and macOS (`ADR-0009`). Finalizing `reference/socket-api.md` required settling two open technical questions:

1. **A2A Compatibility (`OQ-03`):** Whether to enforce wire-level A2A (JSON-RPC 2.0 over HTTP/SSE + Agent Cards) on the local socket or adopt a Lattice-native local protocol aligned with A2A's data model.
2. **Wire Framing & Peer Authentication (`OQ-04`):** How to frame control/hook/mailbox traffic alongside high-frequency PTY streams, and how to prevent a same-UID prompt-injected agent subprocess inside a Seat from spoofing another Seat's lifecycle events or invoking TUI control RPCs.

## Considered Options

- **A2A (`OQ-03`):** **Lattice-native local protocol aligned with A2A `Task`/`Part`/`Artifact` semantics + optional future A2A HTTP bridge** vs. strict wire-level A2A HTTP/SSE over Unix socket + separate TUI socket vs. no A2A alignment.
- **Wire Framing (`OQ-04`):** **JSON-RPC 2.0 (NDJSON) for control/mailbox/graph/hooks + dedicated binary-framed channel for PTY I/O** vs. pure JSON-RPC with base64 PTY chunks vs. binary Protobuf/MessagePack everywhere.
- **Authentication (`OQ-04`):** **Defense-in-depth (`0700` dir, `0600` sockets, OS peer UID check `SO_PEERCRED`/`getpeereid`, and role-scoped handshake tokens — `control_token` for TUI/CLI vs. daemon-issued ephemeral `seat_token` strictly bound to `(run_id, seat_id, instance_id)` for adapters)** vs. UID-only check vs. per-seat socket files/FDs.

## Decision Outcome

1. **A2A Alignment (`OQ-03` resolved):** Use a **Lattice-native local socket protocol** optimized for durable Seats, mailbox acknowledgements/deduplication, harness lifecycle hooks, and live TUI Bundle Graph updates, while structuring message payloads and artifacts using **A2A-aligned `Part` (`text`, `file`, `data`) and `Artifact` semantics** so an external A2A HTTP/JSON-RPC bridge can be added later without redesigning core envelopes.
2. **Dual-Channel Wire Framing (`OQ-04` resolved):**
   - **Control & Event Channel (`control.sock`):** UTF-8 **JSON-RPC 2.0 over Newline-Delimited JSON (NDJSON)** for daemon control, Registry, Bundle Runs, live TUI Bundle Graph subscriptions (`AT-10`), durable mailboxes, and Harness Adapter hooks. Human-debuggable and trivial for lightweight Codex/OpenCode hook scripts to speak without binary codegen.
   - **Binary PTY Channel (`pty.sock`):** Dedicated length-prefixed binary framing for high-frequency PTY output/input bytes, terminal resizes, and terminal screen-state snapshots/diffs without base64 overhead.
3. **Defense-in-Depth Local Peer Auth (`OQ-04` resolved):**
   - Private runtime directory (`0700`) and Unix domain sockets (`0600`) on Linux and macOS.
   - Mandatory OS kernel peer-credential UID verification (`SO_PEERCRED` on Linux; `getpeereid` / `LOCAL_PEERCRED` on macOS).
   - Mandatory `auth.hello` handshake enforcing strict role isolation:
     - `tui` / `cli` clients authenticate using a daemon-generated `control.token` (`0600`, stripped from all spawned agent environments).
     - `adapter` clients and subprocess hooks authenticate using a daemon-issued ephemeral `seat_token` scoped strictly to their own `(run_id, seat_id, instance_id)` and revoked immediately on instance termination or swap.

*Note:* This ADR locks the **wire protocol and security contract**. Implementation language, crates, and `libghostty` remain `proposed` in [ADR-0008](./0008-proposed-implementation-stack.md) pending spike validation.

### Consequences

* **Good**, because lightweight harness hooks (shell/Python/Node/Rust) speak plain NDJSON JSON-RPC 2.0 while TUI PTY rendering gets zero-base64 binary throughput.
* **Good**, because a compromised agent executing shell commands under the user's UID cannot spoof another Seat's completion/review hooks or execute TUI/CLI control RPCs without possessing the separate `control.token` or another Seat's ephemeral token.
* **Good**, because A2A-aligned `Part`/`Artifact` structures preserve clean interoperability if Lattice later exposes external federated A2A endpoints.
* **Bad / Trade-off**, because clients rendering live PTYs manage two Unix socket connections (`control.sock` + `pty.sock`), and the daemon must track per-instance ephemeral seat tokens cleanly across restarts/reconciliation.

### Invariants Enforced

* Every connection must pass OS peer UID verification AND `auth.hello` before any RPC or stream frame is accepted.
* `adapter`-role connections can only read/ack their own Seat's mailbox and emit events for their own `(seat_id, instance_id)`.
* `adapter.display_status` notifications remain strictly non-authoritative (`CON-09`) and must never drive Execution Engine state transitions.
* `control.token` must never be injected into spawned agent/harness process environments (`SEC-04`).

## Links & Open Items

* Resolves: `OQ-03`, `OQ-04`
* Implemented by: [`reference/socket-api.md`](../reference/socket-api.md), [`reference/schemas/socket-message.v1.schema.json`](../reference/schemas/socket-message.v1.schema.json)
* Related: [ADR-0001](./0001-local-first-daemon-and-tui.md), [ADR-0003](./0003-seats-and-replaceable-harnesses.md), [ADR-0008](./0008-proposed-implementation-stack.md), [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md)
