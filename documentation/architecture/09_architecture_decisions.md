# 09. Architecture Decisions

Lattice records architectural decisions using **MADR 4.0** inside [`decisions/`](../decisions/). Each record carries explicit YAML frontmatter (`status: accepted | proposed | deprecated | superseded`) so human engineers and coding agents can immediately distinguish settled invariants from provisional choices.

---

## 9.1 Decision Traceability Matrix

Every architectural direction in [design_decisions.pdf](../sources/design_decisions.pdf) is mapped below:

| ADR | Title | Status | Source Topics Covered (`design_decisions.pdf`) |
| --- | --- | --- | --- |
| [ADR-0000](../decisions/0000-documentation-framework.md) | Documentation Framework & Manual Structure | `accepted` | Meta-decision: arc42 + MADR 4.0 + C4 (Mermaid) + Diátaxis (Docs-as-Code) |
| [ADR-0001](../decisions/0001-local-first-daemon-and-tui.md) | Local-First Authoritative Daemon and Detachable TUI | `accepted` | Local first, native daemon + separate TUI, no mandatory containers/servers |
| [ADR-0002](../decisions/0002-predefined-versioned-bundles.md) | Predefined, Versioned Agent Bundles and Explicit Step Contracts | `accepted` | Agent Bundle, Execution contract, Versioning |
| [ADR-0003](../decisions/0003-seats-and-replaceable-harnesses.md) | Logical Seats, Replaceable Harnesses, and Explicit-Hook Adapters | `accepted` | Seats, Adapters (Claude Code, Codex, OpenCode, future), Local socket API |
| [ADR-0004](../decisions/0004-event-driven-runtime-and-reasoning.md) | Event-Driven Deterministic Runtime with Orchestrator and Dormant Coordinator | `accepted` | Runtime, Coordinator, Orchestrator, Watchdogs, No continuous LLM polling |
| [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md) | Per-Agent Git Worktrees and Independent Security Boundaries | `accepted` | Workspace isolation, Artifact storage, Separate permissions/sandboxing, Secret hygiene |
| [ADR-0006](../decisions/0006-state-recovery-and-optional-replication.md) | Durable State Recovery and Optional Single-Writer Replication | `accepted` | Recovery, Outbox/Checkpoints, Replication (optional async S3, single writer) |
| [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md) | Always-On Local Transcripts/Traces, Opt-In Memory/OTLP, and Native Evaluation | `accepted` | Memory, Telemetry, Evaluation (bounded autonomy, rollback) |
| [ADR-0008](../decisions/0008-proposed-implementation-stack.md) | Core v1 Rust Implementation Stack and Architectural References | `accepted` | Validated via Spikes A/B/C: Rust + `tokio` + bundled `rusqlite` SQLite WAL/FTS5 + `serde-saphyr` YAML 1.2 + `jsonschema` (no-default-features) + `alacritty_terminal`/`portable-pty`/`ratatui`; post-v1 `Mem0` remains candidate |
| [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md) | Platform Support Matrix, v1 Scope Boundary, and Harness Adapter Priority | `accepted` | Linux + macOS (Unix-first, Windows deferred); v1 = Stages 1–6 (Stage 7 post-v1); Codex first, then OpenCode (Claude Code deferred) |
| [ADR-0010](../decisions/0010-agent-bundle-format.md) | Agent Bundle Authoring Format | `accepted` | YAML (1.2 core schema) backed by a strict JSON Schema |
| [ADR-0011](../decisions/0011-rename-workflow-to-agent-bundle.md) | Canonical Terminology — Rename Workflow to Agent Bundle | `accepted` | Full canonical rename: Agent Bundle, Bundle Run, Bundle Registry, Execution Engine (`sources/` PDFs remain untouched v0.1 history) |
| [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md) | Nested Bundle Semantics, Step State-Machine Topology, and TUI Bundle Graph Visualization | `accepted` | Isolated nested Coordinators bubbling escalations, explicit nested workspace binding, cascading cancel, hybrid named-step graph + `parallel` + runtime cycle guards, required TUI Bundle Graph view |
| [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md) | Local Socket Protocol, A2A Alignment, Binary PTY Channel, and Peer Auth | `accepted` | Lattice-native JSON-RPC 2.0 (NDJSON) aligned with A2A `Part`/`Artifact` semantics + binary PTY channel + `0700`/`0600` + UID peer-cred + role/seat-scoped tokens |
| [ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md) | Durable Local Storage Contract, Strict Outbox Durability, FTS5 Search, and Artifact Store Layout | `accepted` | Relational + durable outbox contract targeting SQLite WAL (`synchronous=FULL`) + FTS5 keyword search, per-run artifact dirs (`sha256` + atomic rename), forward-only migrations with pre-migration backup |
| [ADR-0015](../decisions/0015-harness-adapter-contract-and-swap-fidelity.md) | Dual-Mode Harness Adapter Contract, Cross-Harness Swap Fidelity, and Plugin Packaging | `accepted` | Dual-mode (`interactive_pty` default + `structured_stream`), structured swap handoff packet with explicit `fidelity_tier` (`AT-04`), built-in Codex/OpenCode + external `control.sock` plugin contract |
| [ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md) | Worktree Handoff, Container-Free OS Sandboxing, Global YAML Config, and Secret Isolation | `accepted` | Branch-per-seat (`lattice/<run_id>/<seat_id>`) non-destructive handoff, container-free OS sandboxing (Linux `bwrap`/Landlock, macOS Seatbelt, fail-closed on `strict`), YAML 1.2 + JSON Schema `config.yaml`, `env:`/`keychain:`/`file:` secret refs |
| [ADR-0017](../decisions/0017-telemetry-and-evaluation-guardrails.md) | Local OpenTelemetry Taxonomy, Baseline Replay Gates, and Tiered Evaluator Guardrails | `accepted` | Standardized local OTel span/tag taxonomy (`bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`), baseline replay non-regression gate, tiered Evaluator mutation guardrails (`SEC-03`) |
| [ADR-0018](../decisions/0018-licensing-and-dependency-policy.md) | Project License and Dependency License Policy | `accepted` | Dual `MIT OR Apache-2.0` project license; permissive dependency allowlist (no GPL/AGPL copyleft) |
| [ADR-0019](../decisions/0019-pure-rust-terminal-emulation-stack.md) | Pure-Rust v1 Terminal Emulation Stack (`TerminalEmulator` Trait) | `accepted` | `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` + `ratatui 0.30.2` (Spike A verified); `libghostty-vt` retained as optional future backend |
| [ADR-0020](../decisions/0020-semantic-memory-and-optional-cron-hotwash.md) | Local-First Hybrid Semantic Memory and Optional Cron Hotwash Runs | `accepted` | Optional semantic memory and cron hotwash stay off the required path (`CON-01`, `CON-10`) |
| [ADR-0021](../decisions/0021-optional-web-bridge.md) | Optional Same-UID Web Bridge and SSH Remote Attach | `accepted` | The Web UI (`web/server.mjs`) is the only browser peer of the sockets; remotes are Tailcat or SSH loopback forwards; a container may only reverse-proxy |
| [ADR-0022](../decisions/0022-all-in-one-cli-host.md) | All-in-One CLI Host and Default Lattice Port 3478 | `accepted` | `lattice` embeds the daemon and the host API; `lattice tailcat serve` makes a CLI-only computer reachable; default port 3478 on both sides; Tailcat UDP prefers 3478 |
| [ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md) | Machine-Qualified Pane Addresses (`m:w:t:p`) and Hub Relay | `proposed` | Stable per-host identity; `m:w:t:p` / `x@m` targets; hub long-polls each remote so remotes can reach the hub and each other; sender identity + cross-machine replies |
| [ADR-0024](../decisions/0024-security-profiles-single-controller-and-audit.md) | Security Profiles, Single-Controller Lock, Localhost Auth, mTLS Pairing, Private DERP, Signed Releases & Audit | `accepted` | Named profiles (`full`/`work`/`lockdown`/etc.), default 1-peer 5m pairing + single active controller lock, per-boot `host.token`, pure-Rust mTLS pairing + one-time fallback notice, public/private DERP CLI+UI, Ed25519 signed releases, hash-chained `audit.jsonl` |
| [ADR-0025](../decisions/0025-native-os-sandboxing-and-zero-cve-policy.md) | Zero-CVE Native OS Sandboxing & Pure-Rust Transport Strategy | `accepted` | Zero-new-crate Linux Landlock + `bwrap` + seccomp-bpf & macOS Seatbelt (`crates/lattice-sandbox`), per-seat socket proxy, fail-closed `strict` mode, Go pruning + feature-gated pure-Rust transport roadmap |
| [ADR-0026](../decisions/0026-pure-rust-tailcat-rewrite.md) | 100% Pure-Rust Tailcat Rewrite (Zero Go/CGO/gVisor) & Pure-Rust Headless Host | `accepted` | Pure-Rust `crates/lattice-host` (zero Bun/axum), 100% pure-Rust `crates/lattice-tailcat` (`Noise_IKpsk2` + `smoltcp` + DERP v2 + STUN/Disco + public/self-hosted DERP), symmetric Linux/macOS no-exec network-service sandboxing |

---

## 9.2 Deferred Decisions

Decisions explicitly deferred from v0.1 are tracked in [03. Context and Scope](./03_context_and_scope.md) and [11. Risks and Technical Debt](./11_risks_and_technical_debt.md):

- Windows operating system support ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md))
- Initial Claude Code harness adapter ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md))
- Stage 7 opt-in modules (Semantic Memory, S3 Backup, OTLP Export) scheduled post-v1 ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md))
- Resource governance enforcement (budgets, cost caps, concurrency limits, execution timeouts)
- Simultaneous multi-device editing / multi-writer sync
- Numerical RPO / RTO targets
- Advanced telemetry dashboards and bespoke external integrations
- Concrete third-party dependency versions (license policy resolved in [ADR-0018](../decisions/0018-licensing-and-dependency-policy.md); versions pending Stage 1–2 spikes)
