# Spike B Report: Rust Daemon Foundation, Socket Auth, SQLite WAL/FTS5 Outbox & YAML 1.2 Validator

**Date:** 2026-12-10  
**Host Environment:** Linux `x86_64`, `rustc 1.94.1`, `cargo`, `gcc`  
**Spike Crate:** [`spikes/spike-b-daemon/`](../../../spikes/spike-b-daemon/Cargo.toml)  
**Evaluated Against:** [ADR-0008](../../decisions/0008-proposed-implementation-stack.md), [ADR-0010](../../decisions/0010-agent-bundle-format.md), [ADR-0012](../../decisions/0012-nested-bundle-semantics-and-step-graph.md), [ADR-0013](../../decisions/0013-local-socket-protocol-and-auth.md), [ADR-0014](../../decisions/0014-durable-storage-and-artifact-layout.md), [ADR-0018](../../decisions/0018-licensing-and-dependency-policy.md)

---

## 1. Tested Crate Stack & Gotchas Caught

| Concern | Tested Crate & Version | License | Important Empirical Finding |
| --- | --- | --- | --- |
| **Async runtime & Unix IPC** | `tokio 1.54.1` (`rt-multi-thread`, `net`, `io-util`, `sync`, `macros`, `time`) | `MIT` | `UnixStream::peer_cred()` exposes kernel UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS) directly. |
| **Embedded SQLite + FTS5** | `rusqlite 0.44.0` (`features = ["bundled"]`) | `MIT` | Compiles bundled `libsqlite3-sys` cleanly with WAL, `synchronous=FULL`, foreign keys, FTS5 triggers, and `VACUUM INTO` out of the box (zero system `libsqlite3` drift). |
| **YAML 1.2 Parser** | `serde-saphyr 3.0.0` | `MIT OR Apache-2.0` | **Caught bug in default config:** defaults to YAML 1.1 boolean coercion (`yes` -> `true`). Must set `opts.strict_booleans = true` to satisfy `ADR-0010` YAML 1.2 Core Schema (`yes`/`no` remain strings). |
| **JSON Schema Draft 2020-12** | `jsonschema 0.65.0` (`default-features = false`) | `MIT` | **Caught dependency bloat:** default features pull in `reqwest` + `aws-lc-sys` for remote HTTP `$ref` fetching. Using `default-features = false` eliminates all HTTP/TLS crates for lean, offline local-first builds (`CON-01`). |
| **Hashing** | `sha2 0.11.3`, `hex 0.4.3` | `MIT OR Apache-2.0` | Used for SHA-256 `seat_token` hashing (`SEC-04`) and content/migration checksums. |

---

## 2. End-to-End Verification Results

Executed in `--release` mode (`cargo run --release`, **0 warnings**) directly embedding our checked-in schemas (`storage.v1.sqlite.sql`, `agent-bundle.v1.schema.json`, `socket-message.v1.schema.json`, `global-config.v1.schema.json`, `evaluation-policy.v1.schema.json`) and YAML examples via `include_str!`:

| Test Area | Verification Result |
| --- | --- |
| **Stage 1 + Stage 2 Bundle Validation (`ADR-0010`, `ADR-0012`)** | **PASS:** All 3 example bundles (`single-agent`, `coding`, `parallel-coding`) + `config.v1.yaml` + `evaluation-policy.v1.yaml` validated in Rust. Confirmed YAML 1.2 `yes`/`no` stay strings. Negative test rejected unguarded `review -> implement` cycle (`VAL-04`). |
| **Unix Socket Auth & Role Isolation (`ADR-0013`)** | **PASS:** Bound `control.sock` inside `0700` dir with `0600` mode, verified `SO_PEERCRED` UID, rejected pre-`auth.hello` RPC (`-32001`), authenticated `tui` (`control.token`) and `adapter` (SHA-256 hashed `seat_token`). |
| **Adapter Privilege-Escalation Negative Tests (`ADR-0013`)** | **PASS:** Authenticated `adapter` for Seat `coder` received `-32002 FORBIDDEN_SCOPE` when attempting both (1) `bundle.start` (TUI/CLI RPC) and (2) `adapter.hook.event` targeting Seat `reviewer`. |
| **Atomic Outbox, Idempotency & Crash Recovery (`CON-07`, `AT-03`)** | **PASS:** Duplicate `message_id` returned `already_recorded: true`. After aborting daemon and closing SQLite, a fresh daemon startup recovered all 102 unacknowledged outbox messages and returned live FTS5 keyword search hits (`AT-08`) with zero semantic memory enabled. |
| **Consistent Backup (`ADR-0014`)** | **PASS:** `VACUUM INTO` generated a clean `0600` database backup file. |

---

## 3. Measured Performance

| Benchmark | Measured Result |
| --- | --- |
| `control.sock` JSON-RPC 2.0 `system.ping` (200 round trips) | **p50 = 12 µs**, **p95 = 14 µs** |
| SQLite WAL `synchronous = FULL` durable commits (100 serialized transactions) | **411.06 ms total** (**4.11 ms/tx**, **~243 tx/sec**) |

---

## 4. Transitive License Audit (`ADR-0018`)

Audited active Linux dependency graph via `cargo tree --prefix none -f "{l}"` (with `jsonschema` `default-features = false`):
- **100% compliant with `ADR-0018`:** Only `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `Zlib`, `Unicode-3.0`, `Unlicense`, and `MIT-0`.
- **Zero `GPL` / `AGPL` / `LGPL` / `WTFPL` dependencies.**

---

## 5. Recommendation

The entire core v1 Rust stack (**Rust + Tokio + bundled SQLite WAL/FTS5 via `rusqlite` + `serde-saphyr` YAML 1.2 + `jsonschema` no-default-features + `alacritty_terminal`/`portable-pty`/`ratatui`**) is now empirically validated on Linux with zero blockers, sub-20 µs IPC, ~243 full-fsync durable commits/sec, and 100% `ADR-0018` license compliance.

- Graduate [ADR-0008](../../decisions/0008-proposed-implementation-stack.md) core daemon/persistence stack to **`accepted`** (keeping post-v1 `Mem0` candidate as `proposed` under `OQ-10`).
- Proceed to **Spike C (`OQ-02`)**: live `codex-cli 0.175.0` (and `opencode v2.0.21`) hook, streaming transcript, and input-delivery prototype to verify `reference/adapter-contract.md` per `CONV-01`.
