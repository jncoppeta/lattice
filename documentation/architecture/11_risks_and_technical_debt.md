# 11. Risks, Technical Debt, and Open Questions

Because Lattice is in **v0.1 (pre-implementation)**, this section serves as the live register of **technical risks requiring prototype validation**, **open design questions**, and **deferred items**. Future agents must resolve or get explicit user sign-off on relevant `OQ-*` items before locking dependent contracts.

---

## 11.1 Prototype Validation Risks (Must Validate Before Committing)

Explicitly flagged in `system_architecture.pdf` §6, §7, §13 and `design_decisions.pdf`:

| Risk ID | Risk Description | Impact | Required Validation / Mitigation |
| --- | --- | --- | --- |
| **RISK-01** | **Terminal emulation & FFI build risk (`libghostty-vt`):** Spike A verified `libghostty-vt` requires Zig on Linux or `build.rs` GitHub downloads. | **Mitigated** | Resolved via [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md): pure-Rust `alacritty_terminal` + `portable-pty` + `ratatui` behind `TerminalEmulator` trait; `libghostty-vt` optional later. |
| **RISK-02** | **Uneven harness hook/event coverage:** Spike C verified `structured_stream` & native resume for Codex `0.175.0` and OpenCode `2.0.21` (catching Codex cumulative tokens, missing `cost_usd`, and OpenCode omitted `step_finish` on stdout). Interactive PTY hook wiring remains to validate in Stage 2. | Medium (mitigated) | Documented exact quirks in [`adapter-contract.md`](../reference/adapter-contract.md) & [`spike-c-adapter-validation.md`](../reference/spikes/spike-c-adapter-validation.md); complete interactive PTY hook tests in Stage 2. |
| **RISK-03** | **Cross-harness transcript & context portability:** Spike C verified live `codex -> opencode` `AT-04` swap via schema-validated `SwapHandoffPacket` (`reconstructed_history`). Long-session truncation bounds (`summary_only`) remain to test on large multi-turn runs. | Low–Medium | Keep explicit `fidelity_tier` + `omitted_turn_count` metadata on every swap (`ADR-0015`). |
| **RISK-04** | **Crash-loss bounds & non-idempotent side effects:** Streaming transcript flush timing depends on adapter guarantees, and agent shell/git actions may have side effects unsafe to replay on restart. | High — reliability | Use atomic state+outbox commits, explicit restart reconciliation, and idempotency keys where side effects occur (`CON-07`). |
| **RISK-05** | **Third-party dependency versions & licensing:** Core v1 crate versions and licenses were audited via Spikes A–C (`ADR-0008`, `ADR-0018`, 100% permissive). Future crates added in Stages 2–7 must maintain `ADR-0018` compliance. | Low (mitigated) | Enforce license checks (`cargo-deny` / CI check) on every new Cargo dependency. |
| **RISK-06** | **Embedded host runtime size & build dependency:** `lattice` embeds the Bun-compiled host API (~110 MB) and needs Bun at build time to embed it ([ADR-0022](../decisions/0022-all-in-one-cli-host.md)). | Low–Medium | Build warns and falls back to a sibling `lattice-host`; replace with a Rust host API later. Vendored `tailcat` (UDP `ListenPort` patch) must be re-synced on upgrades. |

---

## 11.2 Open Technical Questions Register

Consolidated from `design_decisions.pdf` ("Deferred and unresolved") and `system_architecture.pdf` §13:

| ID | Open Question | Blocks | Status |
| --- | --- | --- | --- |
| **OQ-01** | **Terminal & stack spike validation:** Validate terminal emulation, PTY, Ratatui, daemon IPC, and SQLite stack across Linux and macOS. | Stage 1–2, [ADR-0008](../decisions/0008-proposed-implementation-stack.md) | **Resolved** ([ADR-0008](../decisions/0008-proposed-implementation-stack.md) & [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md) `accepted` via Spikes A–C) |
| **OQ-02** | **Adapter event coverage & transcript normalization:** Prototype **Codex** first, then **OpenCode** ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)) to validate capability matrices and cross-harness swap fidelity (`AT-04`). | Stage 2–3 (Adapters & Seats), `AT-04` | **Verified via Spike C** ([ADR-0015](../decisions/0015-harness-adapter-contract-and-swap-fidelity.md), [`spike-c-adapter-validation.md`](../reference/spikes/spike-c-adapter-validation.md): live streams, resume, metric quirks, & `codex -> opencode` `AT-04` swap passed; interactive PTY hook wiring in Stage 2) |
| **OQ-03** | **A2A mapping & message protocol:** Decide whether Lattice implements full A2A wire compatibility, a documented subset, or an internal schema with an A2A bridge. | Stage 1 (Socket API & Messaging) | **Resolved** ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md): Lattice-native local protocol aligned with A2A `Task`/`Part`/`Artifact` semantics; optional future A2A HTTP bridge) |
| **OQ-04** | **Local socket authentication & wire schema:** Choose transport framing, socket permissions, and local client authentication on Linux & macOS. | Stage 1 (Daemon & Socket API) | **Resolved** ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md): JSON-RPC 2.0 NDJSON + binary PTY channel + `0700`/`0600` + UID peer-cred + role/seat-scoped tokens) |
| **OQ-05** | **Agent Bundle definition format:** Choose authoring format and schema for reusable, shareable Agent Bundles. | Stage 3–4 (Registry & Engine) | **Resolved** ([ADR-0010](../decisions/0010-agent-bundle-format.md): YAML 1.2 + strict JSON Schema) |
| **OQ-06** | **Nested Agent Bundle execution semantics & step graph topology:** Define Coordinator/escalation propagation, workspace binding, cancellation/failure behavior, and cycle/parallel topology. | Stage 4 (Execution Engine), TUI | **Resolved** ([ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md): isolated nested Coordinator, explicit workspace binding, cascading cancel, hybrid named-step state machine + `parallel` + runtime cycle guards + TUI Bundle Graph) |
| **OQ-07** | **SQLite schema & concurrency design:** Specify tables, indexes, WAL/locking strategy, durable outbox schema, and migration tooling. | Stage 1 (Daemon & SQLite) | **Resolved** ([ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md): relational + outbox contract targeting SQLite WAL `synchronous=FULL` + FTS5, per-run artifacts, forward-only migrations with backup; crate choice stays `proposed` in `ADR-0008` pending spike) |
| **OQ-08** | **Worktree integration, conflict handling & sandboxing:** Specify commit/patch handoff mechanics, merge/rebase strategy, conflict escalation, and optional OS sandboxing mechanism on Linux & macOS. | Stage 5 (Workspaces & Security), `AT-05` | **Resolved** ([ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md), [`reference/configuration.md`](../reference/configuration.md): branch-per-seat commits, no silent merges, Linux `bwrap`/Landlock + macOS Seatbelt fail-closed on `strict`) |
| **OQ-09** | **Backup format & snapshot consistency:** Specify consistent SQLite snapshot + incremental replication format, artifact bundling, encryption/key management, and restore protocol. | Stage 7 (Post-v1 Replication) | Open (post-v1) |
| **OQ-10** | **Semantic memory retention & backend:** Specify memory lifecycle/retention policies, consolidation triggers, common interface contract, and evaluate `Mem0` vs. custom hybrid retrieval. | Stage 7 (Post-v1 Memory) | **Resolved** ([ADR-0020](../decisions/0020-semantic-memory-and-optional-cron-hotwash.md): local-first SQLite hybrid FTS5 + optional cosine embeddings behind `MemoryStore` trait, opt-in toggle, pinned + TTL retention, optional cron Hotwash bundle) |
| **OQ-11** | **Evaluation metrics & validation thresholds:** Define baseline comparison metrics, regression test structure, and gating thresholds for permitted automatic bundle updates. | Stage 6 (Native Evaluation), `AT-09` | **Resolved** ([ADR-0017](../decisions/0017-telemetry-and-evaluation-guardrails.md), [`reference/telemetry-and-eval.md`](../reference/telemetry-and-eval.md): deterministic baseline replay non-regression gate + tiered `SEC-03` mutation guardrails) |
| **OQ-12** | **Operating system support matrix:** Decide target OS priority. | Stage 1 (Socket/PTY/Sandbox design) | **Resolved** ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md): Linux + macOS; Windows deferred) |
| **OQ-13** | **Delivery phasing & v1 MVP boundary:** Define v1 scope cutoff vs. post-v1 optional modules. | Planning & Roadmap | **Resolved** ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md): v1 = Stages 1–6; Stage 7 post-v1) |
| **OQ-14** | **Third-party dependency versions & licensing:** Select project license and audit/pin third-party crate & library licenses. | Repo bootstrap / Stage 1 | **Resolved** ([ADR-0018](../decisions/0018-licensing-and-dependency-policy.md) & [ADR-0008](../decisions/0008-proposed-implementation-stack.md): dual `MIT OR Apache-2.0`, core v1 crates pinned & verified 100% permissive in Spikes A–C) |
| **OQ-15** | **Cross-machine trust in the mesh relay:** with [ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md), a connected remote can drive the hub's agents and, through the hub, other remotes. Decide whether to add a per-machine allowlist or per-method policy (for example, read-only peers) beyond the global `LATTICE_MESH=0` switch. | Web bridge / remote access | **Open** (ADR-0023 `proposed`) |

---

## 11.3 Intentionally Deferred Items (Not Technical Debt Yet)

Track these so future agents do **not** implement them prematurely or forget why they are absent:

1. **Resource governance enforcement:** Budgets, cost caps, concurrency limits, and hard execution timeouts (keep basic stall watchdogs and failure detection).
2. **Multi-writer / simultaneous multi-device editing:** Single-writer restore/resume only for initial replication.
3. **Numerical RPO / RTO SLAs:** Define after backup format (`OQ-09`) is designed.
4. **Advanced telemetry dashboards & custom third-party integrations:** Local traces + standard OTLP export first.
