# Local Socket API Reference (v1)

**Status:** Draft v1 (Active Reference)  
**Protocol Version:** `lattice.ipc/v1`  
**Machine-Readable Schema:** [`schemas/socket-message.v1.schema.json`](./schemas/socket-message.v1.schema.json) (JSON Schema Draft 2020-12)  
**Governing ADRs:** [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md), [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md), [ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md), [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md), [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)

---

## 1. Transport & Runtime Directory Layout (Linux & macOS)

Lattice exposes two local Unix domain stream sockets (`AF_UNIX`, `SOCK_STREAM`) inside a user-private runtime directory:

| Platform | Default Runtime Directory (`$LATTICE_RUNTIME_DIR` overrides) | Dir Mode |
| --- | --- | --- |
| **Linux** | `$XDG_RUNTIME_DIR/lattice` (fallback: `/tmp/lattice-<uid>`) | `0700` |
| **macOS** | `$TMPDIR/lattice-<uid>` (or `~/Library/Application Support/Lattice/run`) | `0700` |

### Files Inside Runtime Directory

| File | Mode | Purpose |
| --- | --- | --- |
| `control.sock` | `0600` | UTF-8 **JSON-RPC 2.0 (NDJSON)** channel for daemon control, Registry, Bundle Runs, live TUI Bundle Graph updates, durable mailboxes, and Harness Adapter hooks. |
| `pty.sock` | `0600` | Dedicated **binary-framed** channel for high-frequency PTY byte streams, terminal resizes, and terminal screen-state snapshots/diffs. |
| `control.token` | `0600` | Daemon-generated high-entropy bearer token (256-bit hex) rotated on daemon start; used exclusively by `tui` and `cli` clients. **Never injected into spawned agent environments (`SEC-04`).** |
| `daemon.pid` | `0600` | Active daemon PID and startup nonce for single-instance lock & restart reconciliation. |

The daemon verifies ownership and `0700`/`0600` permissions on startup and refuses to bind inside a world-writable or group-writable directory.

---

## 2. Authentication & Role Authorization

Every connection on both `control.sock` and `pty.sock` must pass **three defense-in-depth checks** ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)):

1. **Filesystem Permissions:** Only the owning user can traverse the `0700` runtime directory and connect to `0600` sockets.
2. **Kernel Peer-Credential UID Check:** On `accept()`, the daemon immediately queries peer UID via `SO_PEERCRED` (Linux) or `getpeereid` / `LOCAL_PEERCRED` (macOS). Any connection whose peer UID != daemon EUID is closed immediately without reading bytes.
3. **Mandatory Handshake (`auth.hello` on `control.sock`, `AUTH_ATTACH` on `pty.sock`):** Before any other RPC method or frame is accepted (enforced with a short handshake timeout, e.g., 5s), the client presents its role and token:

| Client Role | Token Presented | Scope & Restrictions |
| --- | --- | --- |
| **`tui`** | `control.token` | Full read/control access to Registry, Bundle Runs, Bundle Graph subscriptions, Seat inspection/swapping, escalations, approvals, and `pty.sock` attachment. |
| **`cli`** | `control.token` | Administrative and scripting RPCs (bundle registration, starting/cancelling runs, querying status/transcripts, scheduling evaluation). |
| **`adapter`** | Daemon-issued ephemeral `seat_token` | **Strictly scoped to one `(run_id, seat_id, instance_id)` tuple.** Passed to the spawned adapter/hooks via `LATTICE_SEAT_TOKEN` + `LATTICE_CONTROL_SOCKET` + `LATTICE_SEAT_ID`. Can only invoke `adapter.*` and `mailbox.*` methods for its own Seat; **cannot** call `tui`/`cli` RPCs or emit events for any other Seat. Revoked immediately on instance exit, termination, or harness swap. |

> **Threat Model Note:** Even if a prompt-injected agent executes arbitrary shell commands under the local user's UID, it cannot forge another Seat's `completion` or `review` event because it never receives `control.token` or another Seat's ephemeral `seat_token` (`SEC-01`, `SEC-04`).

---

## 3. Wire Framing

### 3.1 Control & Event Channel (`control.sock` — JSON-RPC 2.0 NDJSON)

- **Encoding:** UTF-8 JSON objects delimited by a single `\n` (LF, `0x0A`). Raw newlines inside JSON strings must be escaped (`\n`).
- **Protocol:** Strict **JSON-RPC 2.0** (`"jsonrpc": "2.0"`):
  - **Request:** `{ "jsonrpc": "2.0", "id": "<req-id>", "method": "<namespace.verb>", "params": { ... } }`
  - **Response (Success):** `{ "jsonrpc": "2.0", "id": "<req-id>", "result": { ... } }`
  - **Response (Error):** `{ "jsonrpc": "2.0", "id": "<req-id>", "error": { "code": -32001, "message": "...", "data": { ... } } }`
  - **Notification (no `id`):** `{ "jsonrpc": "2.0", "method": "event.<topic>", "params": { ... } }`
- **Frame Size Cap:** Maximum single JSON line = **4 MiB**. Large blobs (diffs, logs, plans, test suites) **must** be written to the per-run **Artifact Store** and referenced by `Artifact` metadata — never inlined in RPC messages.

### 3.2 Binary PTY Channel (`pty.sock` — Length-Prefixed Binary Frames)

Every frame on `pty.sock` uses a fixed **16-byte big-endian header** followed by `payload_len` raw bytes (maximum payload: 16 MiB):

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|      Magic (0x4C54 "LT")      |  Version (1)  |  Frame Type   |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|            Flags              |           Reserved            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                           Stream ID                           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        Payload Length                         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     Payload Bytes (0..N)                      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

| Frame Type | Code | Direction | Payload Format |
| --- | --- | --- | --- |
| `AUTH_ATTACH` | `0x01` | Client -> Daemon | UTF-8 JSON `{ "control_token": "...", "seat_id": "...", "mode": "screen_state" \| "raw_pty", "cols": 120, "rows": 40 }` |
| `AUTH_OK` | `0x02` | Daemon -> Client | UTF-8 JSON `{ "stream_id": 1, "seat_id": "...", "process_alive": true }` |
| `PTY_OUTPUT` | `0x03` | Daemon -> Client | Raw PTY output bytes (when attached in `raw_pty` mode) |
| `PTY_INPUT` | `0x04` | Client -> Daemon | Raw terminal input bytes forwarded to active Seat PTY |
| `PTY_RESIZE` | `0x05` | Client -> Daemon | 4 bytes big-endian: `[cols: u16][rows: u16]` |
| `SCREEN_SNAPSHOT` | `0x06` | Daemon -> Client | Full serialized terminal emulator cell grid + cursor state (spike-defined per `OQ-01`) |
| `SCREEN_DIFF` | `0x07` | Daemon -> Client | Incremental dirty-row/cell screen delta for low-latency TUI rendering (`OQ-01`) |
| `STREAM_EOF` | `0x08` | Daemon -> Client | UTF-8 JSON `{ "reason": "process_exited" \| "swapped" \| "detached", "exit_code": 0 }` |
| `ERROR` | `0x09` | Daemon -> Client | UTF-8 JSON `{ "code": "UNAUTHORIZED" \| "SEAT_NOT_FOUND" \| "...", "message": "..." }` |

> **Separation Invariant (`CON-02`, `CON-09`):** Frames on `pty.sock` are strictly for human terminal inspection and interactive PTY I/O. Execution Engine state transitions never depend on `pty.sock` traffic.

---

## 4. A2A-Aligned Durable Message Envelope (`OQ-03`)

All durable mailbox messages persisted in the state store and exchanged via `control.sock` follow [`schemas/socket-message.v1.schema.json`](./schemas/socket-message.v1.schema.json) (`$defs.durable_message`):

| Field | Required | Type | Description |
| --- | --- | --- | --- |
| `message_id` | Yes | UUIDv7 / ULID string | Globally unique message identifier; primary key for retry deduplication (`CON-07`). |
| `run_id` | Yes | String | Bundle Run identifier. |
| `correlation_id` | Yes | String | Trace & causal correlation ID linking requests, clarifications, escalations, and responses. |
| `source_seat_id` | Yes | String | Logical sender Seat ID (or reserved system actor: `$runtime`, `$orchestrator`, `$coordinator:<run_id>`). |
| `destination_seat_id` | Yes | String | Logical recipient Seat ID (or reserved system actor). Never an OS PID (`CON-08`). |
| `type` | Yes | Enum | One of the 8 canonical types below. |
| `timestamp` | Yes | RFC 3339 UTC | Creation timestamp set at outbox commit time. |
| `delivery_status` | Yes | Enum | `queued` \| `delivered` \| `acknowledged` \| `dead_letter`. |
| `idempotency_key` | No | String | Explicit key preventing duplicate execution of external side effects on crash recovery (`CON-07`). |
| `parts` | Yes | Array\<Part\> | Non-empty array of **A2A-aligned content parts**: `text` (`{ kind: "text", text }`), `file` (`{ kind: "file", name, mime_type, uri }`), or `data` (`{ kind: "data", data: { ... } }`). |
| `artifacts` | No | Array\<Artifact\> | **A2A-aligned artifact references** (`artifact_id`, `name`, `mime_type`, `uri`, `sha256`, `size_bytes`) pointing into the per-run Artifact Store. |

### Canonical Message Types

| `type` | Typical Flow | Authoritative Effect |
| --- | --- | --- |
| `delegation` | `$runtime` -> `seat` | Assigns a step Execution Contract, inputs, and artifact refs to a Seat. |
| `progress` | `seat` -> `$runtime` | Structured non-terminal progress milestone (persisted for telemetry/TUI). |
| `completion` | `seat` -> `$runtime` | Signals step completion + emitted outputs/artifacts; triggers handoff validation. |
| `failure` | `seat` -> `$runtime` | Signals step failure + structured diagnostic payload; triggers retry or `on_failure`. |
| `clarification` | `seat` -> `$coordinator:<run_id>` | Blocks step (`waiting`) and wakes dormant per-run Coordinator (`CON-04`). |
| `response` | `$coordinator` / `$orchestrator` -> `seat` | Delivers answer to blocked Seat's durable mailbox and resumes execution (`AT-06`). |
| `escalation` | `$coordinator:<child>` -> `$coordinator:<parent>` or `$orchestrator` | Bubbles unresolved judgment up nested Coordinator chain to Orchestrator/user (`ADR-0012`). |
| `cancellation` | `$runtime` -> `seat` / child run | Requests graceful termination and cascades parent -> child cancellation (`ADR-0012`). |

### Durability, Acknowledgement & Deduplication Rules (`CON-07`)

1. **Persist Before Delivery:** Every message is committed atomically with its state mutation in the **Durable Outbox** before transmission on `control.sock`.
2. **Explicit Acknowledgement:** Consumers call `mailbox.ack({ message_id })` only after durably accepting the message. Unacknowledged messages are redelivered on reconnect or daemon restart (`AT-03`).
3. **Deduplication:** Duplicate submissions with an already-committed `message_id` return an idempotent success (`already_recorded: true`) rather than creating duplicate transitions.

---

## 5. JSON-RPC 2.0 Method Catalog (`control.sock`)

### 5.1 Session & Health (`all` roles)

| Method | Role Scope | Summary |
| --- | --- | --- |
| `auth.hello` | Unauthenticated (first call only) | Authenticates `role` (`tui` \| `cli` \| `adapter`) with `control_token` or `seat_token`, negotiates protocol version `lattice.ipc/v1`, returns session info. |
| `system.ping` | `tui`, `cli`, `adapter` | Liveness heartbeat (`{ daemon_time, protocol_version }`). |
| `system.info` | `tui`, `cli` | Returns daemon version, PID, supported OS/adapters, active feature flags (confirming Stage 7 opt-in modules enabled/disabled per `AT-08`). |

### 5.2 Bundle Registry & Bundle Runs (`tui`, `cli`)

| Method | Role Scope | Summary |
| --- | --- | --- |
| `registry.list` | `tui`, `cli` | Lists discoverable Agent Bundles (IDs, latest versions, `discovery.invocation_criteria`, tags). |
| `registry.get` | `tui`, `cli` | Fetches an exact pinned `(bundle_id, version)` definition and its JSON Schema validation digest. |
| `registry.register` | `tui`, `cli` | Runs Stage 1 + Stage 2 validation (`VAL-01`–`VAL-06`) on YAML content and registers a new immutable version. |
| `bundle.start` | `tui`, `cli` | Starts a new Bundle Run pinned to `(bundle_id, version)` with validated `inputs`; returns `{ run_id, pinned_version }`. |
| `bundle.get` | `tui`, `cli` | Returns run status (`queued` \| `running` \| `waiting` \| `completed` \| `failed` \| `cancelled`), pinned version, outputs, and artifact refs. |
| `bundle.cancel` | `tui`, `cli` | Cancels a Bundle Run and cascades cancellation to all active nested child runs (`ADR-0012`). |
| `bundle.graph.get` | `tui`, `cli` | Returns the full renderable **Bundle Graph** snapshot for `run_id`: nodes (`step_id`, `kind`, `title`, live status, seat ID), edges (`on_pass`, `on_reject` with `iterations`/`max_iterations`, `on_failure`), parallel branches, and nested child run links (`AT-10`). |
| `bundle.graph.subscribe` | `tui`, `cli` | Subscribes to live incremental `event.bundle_graph.updated` push notifications for one or all active runs (`AT-10`). |

### 5.3 Seats, Transcripts, Approvals & Escalations (`tui`, `cli`)

| Method | Role Scope | Summary |
| --- | --- | --- |
| `seat.list` | `tui`, `cli` | Lists Seats for a `run_id` (active and exited), including occupying harness, instance status, and pending mailbox count. |
| `seat.get` | `tui`, `cli` | Inspects Seat metadata, capability matrix, worktree path, and durable mailbox summary. |
| `seat.transcript.query` | `tui`, `cli` | Queries persisted structured transcripts with pagination and always-on keyword search (`CON-10`). |
| `seat.swap_harness` | `tui`, `cli` | Replaces the Agent Instance occupying a Seat with another harness (e.g., `codex` -> `opencode`), revoking the old `seat_token` and reconstructing context from normalized history (`AT-04`). |
| `approval.list` | `tui`, `cli` | Lists pending approvals (e.g., Evaluator proposals or review gates). |
| `approval.resolve` | `tui`, `cli` | Approves or rejects a pending approval with rationale; commits atomically to durable outbox. |
| `escalation.respond` | `tui`, `cli` | Submits the Orchestrator/user answer to an open escalation, routing a `response` envelope to the blocked Seat's durable mailbox (`AT-06`). |

### 5.4 Harness Adapter & Hook API (`adapter` — scoped strictly to authenticated Seat)

| Method | Role Scope | Summary |
| --- | --- | --- |
| `adapter.register_capabilities` | `adapter` | Reports adapter version, harness name (`codex`, `opencode`), supported native hooks, streaming transcript fidelity, native session resume support, and available metrics (`CONV-01`, `CONV-02`). |
| `adapter.hook.event` | `adapter` | Emits an explicit, authoritative native lifecycle event (`started`, `progress`, `waiting_input`, `clarification`, `completed`, `failed`, `exited`) with optional `artifacts` and `metrics` (omitted/unavailable metrics recorded as `unknown`). |
| `adapter.transcript.append` | `adapter` | Streams normalized transcript turns/chunks to durable storage as they arrive (`CON-07`). |
| `adapter.display_status` | `adapter` | Reports degraded screen-inferred display status (e.g., `"thinking"`, `"idle"`) strictly for TUI indicators — **ignored by Execution Engine transitions (`CON-09`)**. |
| `mailbox.poll` | `adapter` | Fetches unacknowledged messages queued for the adapter's own `seat_id`. |
| `mailbox.subscribe` | `adapter` | Requests push delivery (`event.mailbox.received`) of new durable messages addressed to the adapter's own `seat_id`. |
| `mailbox.ack` | `adapter` | Durably acknowledges delivery of `message_id` for the adapter's own `seat_id`. |
| `mailbox.send` | `adapter` | Submits a durable outbound message envelope (e.g., `clarification`, `progress`, `completion`, `failure`) whose `source_seat_id` must match the authenticated `seat_id`. |

### 5.5 Daemon Push Notifications (Daemon -> Subscribed Clients)

Notifications omit `"id"` per JSON-RPC 2.0:

- `event.bundle_graph.updated` — Live node/edge/cycle-counter/branch/nested-run diff for the TUI Bundle Graph (`AT-10`).
- `event.run.status_changed` — Bundle Run lifecycle state transitions.
- `event.seat.status_changed` — Seat occupancy, harness swap, or process exit notifications.
- `event.transcript.appended` — Incremental structured transcript entry for subscribed TUI inspectors.
- `event.escalation.opened` — Unresolved escalation bubbling to Orchestrator/TUI (`AT-06`).
- `event.approval.requested` — New pending approval created (e.g., Evaluation proposal).
- `event.mailbox.received` — Durable message pushed to a subscribed `adapter` Seat.

---

## 6. Error Codes

Standard JSON-RPC 2.0 errors (`-32700` Parse error, `-32600` Invalid Request, `-32601` Method not found, `-32602` Invalid params, `-32603` Internal error) plus Lattice application error codes:

| Code | Symbolic Name | Meaning |
| --- | --- | --- |
| `-32001` | `UNAUTHENTICATED` | RPC sent before successful `auth.hello` or invalid token. |
| `-32002` | `FORBIDDEN_SCOPE` | Authenticated role or `seat_token` cannot access requested method or target `seat_id`. |
| `-32003` | `SEAT_TOKEN_REVOKED` | Adapter's ephemeral `seat_token` was revoked after exit or harness swap. |
| `-32010` | `BUNDLE_VALIDATION_FAILED` | Agent Bundle failed Stage 1 JSON Schema or Stage 2 graph validation (`VAL-01`–`VAL-06`). |
| `-32011` | `VERSION_IMMUTABLE` | Attempted to overwrite an already-registered `(bundle_id, version)` pair (`CON-06`). |
| `-32012` | `CYCLE_LIMIT_EXCEEDED` | Runtime cycle guard exhausted `max_iterations` (`ADR-0012`). |
| `-32020` | `NOT_FOUND` | Requested `bundle_id`, `run_id`, `seat_id`, `message_id`, or `approval_id` does not exist. |
| `-32021` | `CONFLICT` | State conflict (e.g., invalid lifecycle transition or concurrent swap in progress). |
| `-32030` | `PAYLOAD_TOO_LARGE` | JSON-RPC line exceeded 4 MiB cap; caller must store blob in Artifact Store. |

---

## 7. Future External A2A HTTP Bridge Mapping

Because Lattice aligns message payloads and artifacts with A2A semantics ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)), an optional post-v1 external A2A HTTP/JSON-RPC bridge maps cleanly without altering internal envelopes:

| Lattice Concept | External A2A Equivalent |
| --- | --- |
| Agent Bundle in Bundle Registry | A2A `AgentCard` skill descriptor |
| `BundleRun` (`run_id`) | A2A `Task` (`id`) |
| `queued` / `running` / `waiting` / `completed` / `failed` / `cancelled` | A2A `submitted` / `working` / `input-required` / `completed` / `failed` / `canceled` |
| `durable_message.parts` (`text` / `file` / `data`) | A2A `Message.parts` (`TextPart` / `FilePart` / `DataPart`) |
| `durable_message.artifacts` | A2A `Artifact` |
| `bundle.start` + `bundle.graph.subscribe` | A2A `SendMessage` / `SendStreamingMessage` (SSE) |

---

## 8. Validated Schema & Wire Examples

- [`schemas/socket-message.v1.schema.json`](./schemas/socket-message.v1.schema.json) — Draft 2020-12 JSON Schema for JSON-RPC 2.0 frames and A2A-aligned durable mailbox envelopes.
- [`examples/socket-messages.v1.json`](./examples/socket-messages.v1.json) — Validated sample wire frames covering `auth.hello`, `bundle.start`, `mailbox.send` (`clarification` with A2A `parts` & `artifacts`), `adapter.hook.event`, and `event.bundle_graph.updated`.
