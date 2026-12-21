# Architecture Decision Records (MADR 4.0)

This directory stores Lattice's Architecture Decision Records following **MADR 4.0** (Markdown Architectural Decision Records) with YAML frontmatter.

## Status Lifecycle

| Status | Meaning for Contributors & Agents |
| --- | --- |
| `accepted` | Settled architectural invariant. Must be respected by code and future changes unless superseded by a new approved ADR. |
| `proposed` | Active proposal or prototype candidate. Do not treat as locked without validation or explicit project-owner approval. |
| `deprecated` | No longer recommended for new work; retained for historical context. |
| `superseded by ADR-XXXX` | Replaced by a newer accepted ADR. Follow the superseding record instead. |

## Decision Log

| ADR | Title | Status | Date |
| --- | --- | --- | --- |
| [0000](./0000-documentation-framework.md) | Adopt arc42 + MADR 4.0 + C4 (Mermaid) + Diátaxis as Docs-as-Code | `accepted` | 2026-12-10 |
| [0001](./0001-local-first-daemon-and-tui.md) | Local-First Authoritative Daemon and Separate Detachable TUI | `accepted` | 2026-12-10 |
| [0002](./0002-predefined-versioned-bundles.md) | Predefined, Versioned Agent Bundles and Explicit Step Execution Contracts | `accepted` | 2026-12-10 |
| [0003](./0003-seats-and-replaceable-harnesses.md) | Logical Seats, Replaceable Agent Instances, and Explicit-Hook Adapters | `accepted` | 2026-12-10 |
| [0004](./0004-event-driven-runtime-and-reasoning.md) | Deterministic Event-Driven Runtime with Orchestrator and Dormant Coordinator | `accepted` | 2026-12-10 |
| [0005](./0005-workspace-isolation-and-security-boundary.md) | Per-Agent Git Worktrees and Independent Security Boundaries | `accepted` | 2026-12-10 |
| [0006](./0006-state-recovery-and-optional-replication.md) | Durable State Recovery and Optional Single-Writer Remote Replication | `accepted` | 2026-12-10 |
| [0007](./0007-optional-memory-telemetry-and-evaluation.md) | Always-On Local Transcripts/Traces, Opt-In Memory/OTLP, and Native Evaluation | `accepted` | 2026-12-10 |
| [0008](./0008-proposed-implementation-stack.md) | Core v1 Rust Implementation Stack and Architectural References | `accepted` | 2026-12-10 |
| [0009](./0009-platform-v1-scope-and-adapter-priority.md) | Platform Support Matrix, v1 Scope Boundary, and Harness Adapter Priority | `accepted` | 2026-12-10 |
| [0010](./0010-agent-bundle-format.md) | YAML Backed by a Strict JSON Schema for Agent Bundles | `accepted` | 2026-12-10 |
| [0011](./0011-rename-workflow-to-agent-bundle.md) | Canonical Terminology — Rename Workflow to Agent Bundle | `accepted` | 2026-12-10 |
| [0012](./0012-nested-bundle-semantics-and-step-graph.md) | Nested Bundle Semantics, Step State-Machine Topology, and TUI Bundle Graph Visualization | `accepted` | 2026-12-10 |
| [0013](./0013-local-socket-protocol-and-auth.md) | Local Socket Protocol, A2A Semantic Alignment, Binary PTY Channel, and Defense-in-Depth Auth | `accepted` | 2026-12-10 |
| [0014](./0014-durable-storage-and-artifact-layout.md) | Durable Local Storage Contract, Strict Outbox Durability, FTS5 Search, and Artifact Store Layout | `accepted` | 2026-12-10 |
| [0015](./0015-harness-adapter-contract-and-swap-fidelity.md) | Dual-Mode Harness Adapter Contract, Cross-Harness Swap Fidelity, and Plugin Packaging | `accepted` | 2026-12-10 |
| [0016](./0016-worktree-sandboxing-config-and-secrets.md) | Worktree Handoff, Container-Free OS Sandboxing, Global YAML Config, and Secret Isolation | `accepted` | 2026-12-10 |
| [0017](./0017-telemetry-and-evaluation-guardrails.md) | Local OpenTelemetry Taxonomy, Baseline Replay Gates, and Tiered Evaluator Guardrails | `accepted` | 2026-12-10 |
| [0018](./0018-licensing-and-dependency-policy.md) | Dual MIT / Apache-2.0 Project License and Permissive Dependency Policy | `accepted` | 2026-12-10 |
| [0019](./0019-pure-rust-terminal-emulation-stack.md) | Pure-Rust v1 Terminal Emulation Stack Behind `TerminalEmulator` Trait | `accepted` | 2026-12-10 |
| [0020](./0020-semantic-memory-and-optional-cron-hotwash.md) | Local-First Hybrid Semantic Memory and Optional Cron Hotwash Runs | `accepted` | 2026-12-11 |
| [0021](./0021-optional-web-bridge.md) | Optional Same-UID Web Bridge and SSH Remote Attach | `accepted` | 2026-12-17 |
| [0022](./0022-all-in-one-cli-host.md) | All-in-One CLI Host and Default Lattice Port 3478 | `accepted` | 2026-12-19 |
| [0023](./0023-machine-qualified-pane-addresses.md) | Machine-Qualified Pane Addresses (`m:w:t:p`) and Hub Relay | `proposed` | 2026-12-19 |
| [0024](./0024-security-profiles-single-controller-and-audit.md) | Security Permission Profiles, Single-Controller Exclusivity, Localhost Auth Hardening, mTLS Pairing, Private DERP, Signed Releases & Audit Logging | `accepted` | 2026-12-21 |
| [0025](./0025-native-os-sandboxing-and-zero-cve-policy.md) | Zero-CVE Native OS Sandboxing Crate (`lattice-sandbox`) and Pure-Rust Transport Transition Strategy | `accepted` | 2026-12-21 |
| [0026](./0026-pure-rust-tailcat-rewrite.md) | 100% Pure-Rust Tailcat Rewrite (Zero Go/CGO/gVisor) & Pure-Rust Headless Host | `accepted` | 2026-12-21 |

## How to Add or Supersede a Decision

1. Copy [`template.md`](./template.md) to `NNNN-short-kebab-title.md` using the next sequential number.
2. Fill in the YAML frontmatter (`status: proposed` until approved, or `accepted` once confirmed).
3. If replacing an existing decision, update the old ADR's `status` to `superseded by ADR-NNNN` and link both ways.
4. Update this table and [`../architecture/09_architecture_decisions.md`](../architecture/09_architecture_decisions.md).
