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

## Mandatory Multi-Machine Compatibility (Always Design for Connected Peers)

Lattice is **ALWAYS multi-machine** — workspaces, panes, agents, traces, evals, datasets, uploads, and settings operate across `local` plus connected remote machines over Tailcat, SSH tunnels, and the Hub mesh (`web/mesh.mjs` / `POST /api/rpc?machine=<id>`). Whenever designing or implementing **any** feature, RPC, CLI command, storage schema, or UI view, you **MUST** ensure full multi-machine compatibility:

1. **Never assume single-host / local-only state:**
   - Every targetable entity (workspaces, tabs, panes, traces, spans, scores, dataset items, flags, uploads) must carry and respect machine-qualified identity (`origin_machine_id` / `m<id>:w<id>:t<id>:p<id>` / `--machine <id>` / `target@machine`).
   - Composite keys and deduplication must include `origin_machine_id` so IDs from different machines never collide.
2. **Parallel scatter-gather with partial-failure resilience:**
   - Any cross-machine read, search, import, or fan-out operation MUST query connected machines in **parallel** (e.g. `tokio::task::JoinSet` / `Promise.allSettled` with bounded channels and per-peer timeouts) — never sequentially.
   - An offline, sleeping, or slow remote peer must **never** fail or block healthy peers; always return partial results alongside per-peer status (`ok | timeout | offline | error`).
3. **Transport, latency & clock-skew safety:**
   - Work cleanly over both Tailcat (default) and SSH transports without requiring root/privileged ports or local filesystem sharing with remote peers.
   - Account for host clock drift across machines when merging/sorting cross-machine timelines or traces, and avoid chatty round-trips over high-latency peer links.
4. **Verify multi-machine behavior before marking done:**
   - Test both local and remote/peer routing (including at least one offline/unreachable peer case) in unit/integration tests and live verification whenever touching RPCs, TUI, CLI targeting, tracing, evals, or Web UI features.

## Mandatory Simple Mesh RBAC Policy on Every Feature

Every Lattice feature that can be accessed over the mesh **MUST** obey Lattice's simple, boolean Mesh RBAC policy model (`MeshRbacPolicy` in `crates/lattice-storage/src/mesh_policy.rs` — currently **16 toggles**):

1. **Simple boolean ON/OFF exposure toggle on every feature (15 default `true` / ON, ONLY `policy_remote_update` defaults `false` / OFF):**
   - Every new or existing Lattice feature MUST map to a boolean exposure toggle in `MeshRbacPolicy` (and `MeshRbacPolicy::required_policy_for_rpc` / `required_policies_for_rpc`), defaulting to `true` (ON) so existing multi-machine workflows work out of the box.
   - Keep policies strictly as **simple boolean ON/OFF exposure toggles** — NEVER introduce complex ACL hierarchies, per-user matrices, or nested role policies.
   - File access MUST stay split into **File Explorer** (`files_read`, `files_write`) vs **File Transfer / Anti-Exfiltration** (`files_upload`, `files_download`), where `files_upload`/`files_download` enforce unconditionally across UI-to-machine and machine-to-machine paths.
   - **Policy Access** has two dedicated toggles:
     - `policy_read` (default `true` / ON): allows Web UI & remote mesh peers to inspect this machine's policies (`policy.get`). When OFF, remote/UI policy reads return `policy_key: "policy_read"` while local CLI `lattice policy list` still works.
     - `policy_remote_update` (default `false` / OFF — the **ONLY** toggle defaulting OFF): controls whether Web UI, `control-bus`, and remote mesh peers may mutate policies via `policy.set`/`policy.reset`.
2. **Local CLI-first mutation with explicit opt-in remote/UI policy updates (`policy_remote_update`):**
   - By default (`policy_remote_update=false`), Mesh RBAC policies can ONLY be mutated locally via the `lattice` CLI (`lattice policy set <feature|all> on|off` and `lattice policy reset`), enforced at the daemon IPC layer (`is_local_cli_control` -> `ERR_FORBIDDEN_SCOPE` with `data: { policy_key: "policy_remote_update" }`) and never writable through `settings.update` / `settings.set` or `Adapter` clients.
   - Only after a local operator explicitly runs `lattice policy set policy_remote_update on` may the Web UI or remote mesh peers call `policy.set`/`policy.reset` (and they may toggle `policy_remote_update` back OFF, after which it can never be re-enabled remotely). `lattice policy set all on` leaves `policy_remote_update` OFF; `lattice policy reset` restores 15 ON + `policy_remote_update=false`.
   - **mTLS security-transport toggle:** mTLS can always be toggled ON/OFF, uploaded with certificates (`ca.crt` / client or server cert / private key), and live-tested directly from the local host Web UI (as well as the `lattice` CLI).
3. **Mandatory asymmetric enforcement:**
   - Disabling a feature on Node A MUST block remote mesh peers from invoking that feature on Node A, while Node A MUST still be able to invoke that feature on remote peers where it remains enabled.

## Mandatory Release, Semantic Versioning & CVE Remediation on Every Push (CLI + Web UI)

Every commit pushed to `origin` (`github.com/jncoppeta/lattice`) **MUST** keep **both** Lattice components (`lattice` CLI and `web/` Web UI) version-controlled in lockstep with a SemVer bump, passing tests/builds, a clean security/CVE scan, and a fresh private release:

1. **Keep the repository strictly PRIVATE:** `github.com/jncoppeta/lattice` must ALWAYS remain private (`isPrivate: true`). Never change repo visibility to public.
2. **Synchronized Semantic Versioning (`MAJOR.MINOR.PATCH`, starting at `0.1.0`) for BOTH CLI and Web UI:**
   - Keep `[workspace.package] version` in `Cargo.toml` AND `version` in `web/package.json` (plus `web/package-lock.json` top-level `version` and `packages[""].version`) bumped together on every release push (`patch` for fixes/remediation, `minor` for features, `major` for breaking changes).
   - Both the CLI (`lattice --version`, `system.update.*`) and the Web UI (`/api/updates`, Updates & Info popout) surface this SemVer version and git revision so users always see accurate update status for both components.
3. **Mandatory Security Scans & CVE Remediation (Blocking Gate — CLI + Web UI):**
   - Scan Rust dependencies & compiled binary: `grype file:Cargo.lock --fail-on medium` and `grype file:dist/lattice-linux-x86_64 --fail-on medium` (plus Depot `VULN_POLICY` gate / `cargo audit` / OSV).
   - Scan Web UI dependencies: `grype file:web/package-lock.json --fail-on medium` (avoids Depot npm-mirror `405` on `npm audit`).
   - **Remediate all Medium, High, and Critical CVEs across both Rust and Node/Web UI before pushing or tagging** (update/replace vulnerable dependencies; prefer pure-Rust zero-C crates; never bypass security gates or suppress unfixed CVEs).
4. **Compile, Verify & Publish Private Release (CLI + Web UI):**
   - CLI gate: pass `cargo test --workspace --exclude lattice-pty`, `cargo test -p lattice-pty --no-default-features`, and `cargo build --release -p lattice` with **0 warnings**.
   - Web UI gate: pass `cd web && node --test tests/*.test.mjs && npm run build` cleanly.
   - Run `./scripts/release.sh <version>` to bump both `Cargo.toml` and `web/package.json` (and `web/package-lock.json`), run all CVE scans + CLI/Web UI tests + builds, package `lattice-linux-x86_64` (+ `.sha256`) and `lattice-web-<version>.tar.gz` (+ `.sha256`), tag `v<version>`, push the tag, and upload release assets to the **private** GitHub Release so `lattice upgrade` and the Web UI auto-updater always have verified artifacts.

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
- **Durable Storage & Artifacts (`ADR-0014`):** Embedded pure-Rust **Fjall** LSM-tree (`fjall 3.1.13`, `storage_engine: "fjall-lsm-pure-rust"`, zero C SQLite dependencies) with concurrent multi-writer + MVCC snapshots, physically separate `memories_hot` / `memories_cold` partitions (30d demote, +60d roll-off), `local_traces` with aggressive `<=7d` roll-off, and per-run artifact dirs (`runs/<run_id>/artifacts/<name>` with atomic write-then-rename + `sha256`).
- **Harness Adapter Contract (`ADR-0015`):** Dual-mode contract ([`adapter-contract.md`](./documentation/reference/adapter-contract.md)) — default `interactive_pty` + hooks/sidecar plus `structured_stream`, structured Seat swap handoff packets with explicit `fidelity_tier` (`AT-04`), and built-in Codex/OpenCode + external `control.sock` plugin packaging.
- **Workspaces, Sandboxing, Config & Secrets (`ADR-0016`):** Branch-per-seat Git worktrees (`lattice/<run_id>/<seat_id>`) with no silent auto-merge, container-free OS sandboxing (Linux `bwrap`/Landlock, macOS Seatbelt; fail-closed on `strict`), YAML 1.2 + JSON Schema `config.yaml`, and typed `env:`/`keychain:`/`file:` secret refs ([`configuration.md`](./documentation/reference/configuration.md)).
- **Telemetry & Evaluation (`ADR-0017`):** Local OpenTelemetry span/tag taxonomy (`bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`), deterministic baseline replay non-regression gate, and tiered `SEC-03` Evaluator mutation guardrails ([`telemetry-and-eval.md`](./documentation/reference/telemetry-and-eval.md)).
- **Licensing (`ADR-0018`):** Dual `MIT OR Apache-2.0` project license; permissive dependency allowlist only (no GPL/AGPL copyleft).
- **Implementation Stack (`ADR-0008`, `ADR-0019`):** Accepted Rust Cargo workspace (`crates/lattice-core`, `lattice-storage`, `lattice-ipc`, `lattice-daemon` library, and the sole binary crate `crates/lattice`) using `tokio 1.54.1`, pure-Rust `fjall 3.1.13` (embedded LSM-tree, zero C SQLite), `serde-saphyr 3.0.0` (`strict_booleans=true`), `jsonschema 0.65.0` (`default-features=false`), and `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` + `ratatui 0.30.2` behind `TerminalEmulator`.

## Required Documentation Updates With Code Changes

Every meaningful change must keep the manual synchronized:

- **Architecture / new decision or spike result** -> Add/update an ADR in `documentation/decisions/` (from `template.md`) and update `documentation/architecture/09_architecture_decisions.md` + `11_risks_and_technical_debt.md`.
- **Component boundary or runtime flow change** -> Update `05_building_block_view.md` and/or `06_runtime_view.md`.
- **New or changed contract/schema/CLI** -> Document under `documentation/reference/`.
- **New repeatable extension pattern** -> Add/update a playbook under `documentation/guides/`.
- **New domain term** -> Add to `documentation/architecture/12_glossary.md`.
