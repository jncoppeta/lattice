# Lattice — Agent Instructions

This repository houses **Lattice**, a local-first, extensible multi-agent bundle framework.

## Strictly Two Components (No Third Binary or Service)

Lattice ships and runs as **ONLY TWO components** — never add, build, install, or reference a third binary or service:

1. **`lattice` CLI binary** (`crates/lattice/src/main.rs` — the **only** executable binary in the Cargo workspace). This single binary acts as:
   - The **CLI** (`lattice workspace|tab|pane|dag|watch|ask|tell|...`),
   - The **interactive TUI** (bare `lattice` / `lattice attach`),
   - The **background daemon** (`lattice daemon start|stop|status|version`, systemd unit `lattice.service`, internal library crate `crates/lattice-daemon`), and
   - The **remote host / Tailcat transport** (`lattice tailcat serve` / `lattice host start`).
2. **Web UI server** (`web/server.mjs` + SvelteKit build, systemd unit `lattice-ui.service`, default port `3478`).

**Hard rules for all agents and contributors:**
- **No third binary or service:** Do NOT create, package, or reference a separate daemon binary (`latticed`), sidecar (`lattice-web`, `lattice-pane`), or any third systemd/Docker service.
- **All daemon updates and checks use the `lattice` CLI:** Use `lattice daemon start|stop|status|version`, `lattice ping`, `lattice info`, and `<runtime_dir>/daemon.pid` — never inspect, spawn, or signal a separate daemon binary name.
- **Build the CLI with `cargo build -p lattice`:** Only the `lattice` crate defines a binary target; all other crates under `crates/` are internal libraries.

## Canonical System Manual

Before designing, modifying, or adding any subsystem, read **[`documentation/README.md`](./documentation/README.md)** and follow its **Reading Routing Table**.

Lattice's documentation uses a Docs-as-Code stack (**arc42 + MADR 4.0 + C4 in Mermaid + Diátaxis**):

- [`documentation/architecture/`](./documentation/architecture/) — 12-section arc42 blueprint (goals, constraints, scope, building blocks, runtime flows, deployment, cross-cutting concepts, quality scenarios `AT-01`–`AT-09`, risks/open questions `OQ-01`–`OQ-14`, glossary).
- [`documentation/decisions/`](./documentation/decisions/) — MADR 4.0 decision records (`status: accepted | proposed | deprecated | superseded`).
- [`documentation/reference/`](./documentation/reference/) — Authoritative technical specifications (wire schemas, DB schema, YAML bundle schema, adapter contracts, CLI) populated as contracts finalize.
- [`documentation/guides/`](./documentation/guides/) — Task-oriented modification playbooks for contributors and future agents.
- [`documentation/sources/`](./documentation/sources/) — Frozen v0.1 input PDFs (read-only historical baseline; do not edit).

## Authority Rules

1. **Never violate `accepted` invariants** in [`documentation/architecture/02_constraints.md`](./documentation/architecture/02_constraints.md) or ADRs with `status: accepted` (`ADR-0000`–`ADR-0019`) without proposing a superseding ADR and obtaining explicit project-owner approval.
2. **Do not treat post-v1 `proposed` choices as settled.** Stage 7 optional modules (`OQ-09` remote backup format, `OQ-10` semantic memory / `Mem0` candidate) and optional future `libghostty-vt` support remain provisional until prioritized.
3. **Check open questions (`OQ-*`) first.** Before locking a contract or schema, consult [`documentation/architecture/11_risks_and_technical_debt.md`](./documentation/architecture/11_risks_and_technical_debt.md) and confirm unresolved decisions with the project owner.
4. **Distinguish verified facts from unknowns.** Never fabricate unavailable metrics (`CONV-02`) or claim cross-harness parity without prototypes (`CONV-01`).

## Current Locked Boundaries (v1)

- **Target OS (`ADR-0009`):** Linux + macOS (Unix-first; Windows deferred).
- **v1 Scope (`ADR-0009`):** Stages 1–6 (daemon, local state/socket/outbox, PTY/TUI, seats/recovery, Execution Engine/orchestrator/coordinator, Git worktrees/security, local telemetry, versioning, native evaluation). Stage 7 opt-in modules (semantic memory, remote S3 backup, external OTLP export) are post-v1; interfaces must degrade cleanly when disabled (`CON-10`, `AT-08`).
- **Harness Adapter Priority (`ADR-0009`):** **Codex** first, then **OpenCode** (**Claude Code** deferred for now; adapter contract remains harness-agnostic).
- **Canonical Terminology (`ADR-0011`):** Use **Agent Bundle**, **Bundle Run**, **Bundle Registry**, and **Execution Engine** everywhere in code, schemas, CLI, and living docs (the frozen PDFs in `documentation/sources/` use the legacy v0.1 term "workflow").
- **Agent Bundles & Step Graph (`ADR-0010`, `ADR-0012`):** **YAML (1.2 core schema) backed by a strict JSON Schema** ([`agent-bundle-schema.md`](./documentation/reference/agent-bundle-schema.md)). Hybrid named-step state machine (`agent`, `bundle`, `parallel` steps) with mandatory runtime-enforced `max_iterations` cycle guards, isolated per-run nested Coordinators, explicit nested workspace binding, cascading parent -> child cancellation, and a required live **TUI Bundle Graph visualization** (`AT-10`).
- **Local Socket API (`ADR-0013`):** Dual Unix domain sockets ([`socket-api.md`](./documentation/reference/socket-api.md)) — JSON-RPC 2.0 (NDJSON) aligned with A2A `Part`/`Artifact` semantics on `control.sock` + dedicated binary-framed PTY stream on `pty.sock`, secured by `0700`/`0600` permissions, OS peer UID checks (`SO_PEERCRED`/`getpeereid`), `control.token` (`tui`/`cli`), and ephemeral Seat-scoped `seat_token` (`adapter`).
- **Web UI Server (`ADR-0021`, `ADR-0022`, proposed `ADR-0023`):** The SvelteKit Web UI (`web/server.mjs`, `lattice-ui.service`) is a same-UID loopback client of those sockets on port 3478. Pane targets may be machine-qualified (`m:w:t:p`, `x@m`); the hub relays between connected hosts (`web/mesh.mjs`). `lattice` embeds a headless copy of that server for CLI-only computers (`lattice host start` / `lattice tailcat serve`). A container may reverse-proxy the port and must not receive the runtime directory.
- **Durable Storage & Artifacts (`ADR-0014`):** Relational + outbox contract ([`storage-schema.md`](./documentation/reference/storage-schema.md)) targeting SQLite WAL (`synchronous=FULL`, single-writer serialized daemon connection) + built-in FTS5 transcript search, per-run artifact dirs (`runs/<run_id>/artifacts/<name>` with atomic write-then-rename + `sha256`), and forward-only SQL migrations with pre-migration DB backups.
- **Harness Adapter Contract (`ADR-0015`):** Dual-mode contract ([`adapter-contract.md`](./documentation/reference/adapter-contract.md)) — default `interactive_pty` + hooks/sidecar plus `structured_stream`, structured Seat swap handoff packets with explicit `fidelity_tier` (`AT-04`), and built-in Codex/OpenCode + external `control.sock` plugin packaging.
- **Workspaces, Sandboxing, Config & Secrets (`ADR-0016`):** Branch-per-seat Git worktrees (`lattice/<run_id>/<seat_id>`) with no silent auto-merge, container-free OS sandboxing (Linux `bwrap`/Landlock, macOS Seatbelt; fail-closed on `strict`), YAML 1.2 + JSON Schema `config.yaml`, and typed `env:`/`keychain:`/`file:` secret refs ([`configuration.md`](./documentation/reference/configuration.md)).
- **Telemetry & Evaluation (`ADR-0017`):** Local OpenTelemetry span/tag taxonomy (`bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`), deterministic baseline replay non-regression gate, and tiered `SEC-03` Evaluator mutation guardrails ([`telemetry-and-eval.md`](./documentation/reference/telemetry-and-eval.md)).
- **Licensing (`ADR-0018`):** Dual `MIT OR Apache-2.0` project license; permissive dependency allowlist only (no GPL/AGPL copyleft).
- **Implementation Stack (`ADR-0008`, `ADR-0019`):** Accepted Rust Cargo workspace (`crates/lattice-core`, `lattice-storage`, `lattice-ipc`, `lattice-daemon` library, and the sole binary crate `crates/lattice`) using `tokio 1.54.1`, bundled `rusqlite 0.44.0` (SQLite WAL/FTS5), `serde-saphyr 3.0.0` (`strict_booleans=true`), `jsonschema 0.65.0` (`default-features=false`), and `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` + `ratatui 0.30.2` behind `TerminalEmulator`.

## Required Documentation Updates With Code Changes

Every meaningful change must keep the manual synchronized:

- **Architecture / new decision or spike result** -> Add/update an ADR in `documentation/decisions/` (from `template.md`) and update `documentation/architecture/09_architecture_decisions.md` + `11_risks_and_technical_debt.md`.
- **Component boundary or runtime flow change** -> Update `05_building_block_view.md` and/or `06_runtime_view.md`.
- **New or changed contract/schema/CLI** -> Document under `documentation/reference/`.
- **New repeatable extension pattern** -> Add/update a playbook under `documentation/guides/`.
- **New domain term** -> Add to `documentation/architecture/12_glossary.md`.
