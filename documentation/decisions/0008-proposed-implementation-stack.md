---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf §Proposed, Spike A/B/C reports, ADR-0019]
---

# ADR-0008: Core v1 Rust Implementation Stack and Architectural References

> **Graduation Note (2026-12-10):** Graduated from `proposed` to **`accepted`** after **Spike A** ([`spike-a-terminal-validation.md`](../reference/spikes/spike-a-terminal-validation.md)), **Spike B** ([`spike-b-daemon-foundation.md`](../reference/spikes/spike-b-daemon-foundation.md)), and **Spike C** ([`spike-c-adapter-validation.md`](../reference/spikes/spike-c-adapter-validation.md)) empirically validated every core v1 component on Linux (`rustc 1.94.1`) with 100% `ADR-0018` license compliance. Post-v1 semantic memory (`Mem0` candidate, `OQ-10`) remains `proposed` for Stage 7.

## Context and Problem Statement

Lattice's accepted architectural decisions (`ADR-0001`–`ADR-0007`, `ADR-0009`–`ADR-0019`) required an empirically validated native implementation stack for Linux and macOS that delivers local-first execution without containers, strict crash durability, sub-millisecond IPC, full terminal emulation fidelity, and permissive licensing (`ADR-0018`).

## Validated & Accepted v1 Stack

| Subsystem | Accepted v1 Choice | License | Empirical Validation |
| --- | --- | --- | --- |
| **Language & Workspace** | Rust (Edition 2024, MSRV >= `1.89`, Cargo workspace) | `MIT OR Apache-2.0` | Spikes A, B, C (0 warnings) |
| **Async Runtime & Unix IPC** | `tokio 1.54.1` (`UnixListener`, `UnixStream::peer_cred()`) | `MIT` | Spike B (`control.sock` ping p50 = 12 µs, `SO_PEERCRED` verified) |
| **Durable Local Database** | Bundled SQLite via `rusqlite 0.44.0` (`features = ["bundled"]`), WAL + `synchronous=FULL` + FTS5 + `VACUUM INTO` | `MIT` | Spike B (243 fsync'd tx/sec, crash recovery + FTS5 verified) |
| **YAML 1.2 + JSON Schema** | `serde-saphyr 3.0.0` (`strict_booleans = true`) + `jsonschema 0.65.0` (`default-features = false`) | `MIT OR Apache-2.0` / `MIT` | Spike B (all 5 schemas + examples validated; YAML 1.2 & VAL-04 verified) |
| **TUI Rendering** | `ratatui 0.30.2` | `MIT` | Spike A (120×40 split-pane mean 122 µs / p95 132 µs) |
| **Terminal Emulation & PTYs** | `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` behind internal `TerminalEmulator` trait ([ADR-0019](./0019-pure-rust-terminal-emulation-stack.md)); `libghostty-vt` optional future backend | `Apache-2.0` / `MIT` | Spike A (14/14 fidelity, true reflow, native dirty-row `TermDamage`, 45.6 MiB/s) |
| **Structured Messaging** | Lattice-native JSON-RPC 2.0 NDJSON + A2A-aligned `Part`/`Artifact` semantics + binary `pty.sock` ([ADR-0013](./0013-local-socket-protocol-and-auth.md)) | `MIT OR Apache-2.0` | Spike B + `socket-message.v1.schema.json` |
| **First-Party Harness Adapters** | Built-in `codex` (`0.175.0`) + `opencode` (`2.0.21`) + external `control.sock` plugins ([ADR-0015](./0015-harness-adapter-contract-and-swap-fidelity.md)) | `MIT OR Apache-2.0` | Spike C (live JSON streams, resume, & `AT-04` swap verified) |
| **Post-v1 Candidates (Still Proposed)** | Optional semantic memory (`Mem0` candidate, `OQ-10`); optional S3 replication (`OQ-09`); optional `libghostty-vt` backend | Pending Stage 7 | Deferred past v1 ([ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md)) |
| **Architectural References** | **Herdr** (daemon reference), **OpenRig** (seat continuity inspiration), **Treehouse** (worktree reference) | Conceptual only | Not runtime dependencies |

## Decision Outcome

**Accepted for v1.** All core v1 subsystems use the validated pure-Rust workspace + bundled SQLite stack above, enforcing `serde-saphyr` `strict_booleans = true` (YAML 1.2), `jsonschema` `default-features = false` (no hidden HTTP/TLS deps), and `alacritty_terminal` behind the internal `TerminalEmulator` trait.

### Consequences

* **Good**, because the entire workspace compiles cleanly on Linux and macOS with `cargo` + `cc` only — zero Zig, zero Docker, zero external DB servers, zero `build.rs` network downloads (`CON-01`).
* **Good**, because 100% of active transitive dependencies across Spikes A, B, and C comply with [ADR-0018](./0018-licensing-and-dependency-policy.md) (zero GPL/AGPL).
* **Bad / Trade-off**, because `libghostty-vt` and Stage 7 semantic memory (`Mem0`) remain deferred until post-v1 / upstream Linux prebuilt maturity.

### Invariants Enforced

* `serde-saphyr` must always run with `strict_booleans = true` (`ADR-0010`).
* `jsonschema` must always disable default HTTP fetching (`default-features = false`, `CON-01`).
* `rusqlite` uses bundled SQLite with WAL + `synchronous = FULL` + `foreign_keys = ON` (`ADR-0014`).
* Every new workspace dependency must satisfy [ADR-0018](./0018-licensing-and-dependency-policy.md).

## Links & Open Items

* Evidence: [`spike-a-terminal-validation.md`](../reference/spikes/spike-a-terminal-validation.md), [`spike-b-daemon-foundation.md`](../reference/spikes/spike-b-daemon-foundation.md), [`spike-c-adapter-validation.md`](../reference/spikes/spike-c-adapter-validation.md)
* Related: [ADR-0013](./0013-local-socket-protocol-and-auth.md), [ADR-0014](./0014-durable-storage-and-artifact-layout.md), [ADR-0015](./0015-harness-adapter-contract-and-swap-fidelity.md), [ADR-0018](./0018-licensing-and-dependency-policy.md), [ADR-0019](./0019-pure-rust-terminal-emulation-stack.md)
* Post-v1 open items only: `OQ-09` (backup format), `OQ-10` (semantic memory / `Mem0`)
