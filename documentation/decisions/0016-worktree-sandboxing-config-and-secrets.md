---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-08 and SEC-04, design_decisions.pdf, system_architecture.pdf §9 §12]
---

# ADR-0016: Worktree Handoff, Container-Free OS Sandboxing, Global YAML Config, and Secret Isolation

## Context and Problem Statement

Lattice runs concurrent code-modifying agents in isolated Git worktrees (`ADR-0005`, `AT-05`) while requiring local-first operation without containers (`CON-01`), independent security boundaries (`SEC-01`, `SEC-02`), and separate secret storage with export redaction (`SEC-04`). Finalizing `reference/configuration.md` (`OQ-08`) required deciding:

1. How concurrent isolated Git worktree changes are handed off, integrated, and conflict-resolved without clobbering the user's checked-out working tree.
2. How optional OS sandboxing works natively on Linux and macOS (`ADR-0009`) without containers.
3. What format global configuration uses and how secrets are resolved and isolated.

## Considered Options

- **Worktree Integration:** **Branch-per-seat commits (`lattice/<run_id>/<seat_id>`) + explicit commit/patch handoff; never auto-merge into user's active branch** vs. auto-merge onto a run integration branch vs. ephemeral `.patch`-only export.
- **OS Sandboxing:** **Layered defense (Lattice tool/path/credential enforcement + container-free native OS sandboxing: Linux `bwrap`/Landlock, macOS Seatbelt + harness passthrough, failing closed on `sandbox: strict`)** vs. harness-only sandboxing vs. mandatory OS sandboxing everywhere.
- **Config & Secrets:** **YAML 1.2 + strict JSON Schema for `config.yaml` + pluggable secret references (`env:<VAR>`, OS keychain, or dedicated `0600` secrets file; never inline raw secrets)** vs. TOML config vs. `env:`-only secrets.

## Decision Outcome

1. **Non-Destructive Worktree Integration (`OQ-08` resolved):**
   - Each `isolated_worktree` Seat receives a dedicated Git worktree and branch named `lattice/<run_id>/<seat_id>` under `<data_dir>/worktrees/<run_id>/<seat_id>`.
   - Handoffs pass explicit commit SHAs or patch artifact references. Lattice **never silently merges** into the user's checked-out branch; integration and conflict resolution route explicitly to an integrator step, Coordinator, or user approval (`AT-05`).
2. **Layered Container-Free OS Sandboxing (`OQ-08` resolved):**
   - Lattice always enforces role tool allowlists, workspace path boundaries, and environment/credential scrubbing (`SEC-01`, `SEC-04`).
   - Optional OS-level process sandboxing uses container-free native primitives (**Linux:** `bubblewrap` (`bwrap`) / Landlock LSM; **macOS:** Seatbelt `sandbox-exec` profiles) layered with harness-native sandbox flags where supported (`adapter_capabilities.sandbox_passthrough`).
   - When a role declares `permissions.sandbox: strict` and no supported OS sandbox primitive is available on the host, the daemon **fails closed** and refuses to launch the Agent Instance.
3. **Global Config & Secret Isolation (`SEC-04` resolved):**
   - Global configuration uses **YAML 1.2 backed by a strict JSON Schema** (`config.yaml` matching Agent Bundle authoring in `ADR-0010`), validated strictly on daemon startup.
   - Raw secrets are forbidden in `config.yaml`, Agent Bundles, `lattice.db`, and artifacts. Secret fields accept typed references only (`env:<VAR>`, `keychain:<service>/<account>`, or `file:<secret_name>` backed by a separate `0600` secrets store), and resolved values are registered into the daemon's redaction filter prior to writing logs, transcripts, OTLP exports, or remote backups.

### Consequences

* **Good**, because concurrent coding Seats never touch the user's working tree or race on a shared Git index (`AT-05`), and failed runs retain inspectable Git worktrees until cleaned up.
* **Good**, because container-free OS sandboxing keeps Lattice 100% local-first (`CON-01`) while still giving fail-closed confinement when `sandbox: strict` is requested.
* **Good**, because unifying on YAML 1.2 + JSON Schema for both `config.yaml` and Agent Bundles keeps validation and tooling uniform across the codebase.
* **Bad / Trade-off**, because Linux `bwrap`/Landlock availability varies across distros/kernels and macOS Seatbelt profiles require careful path allowlisting (must be verified on target hosts during Stage 5).

### Invariants Enforced

* Lattice never auto-merges Seat worktree branches into the user's active checked-out branch without explicit integration/approval.
* `permissions.sandbox: strict` always fails closed if OS sandboxing is unavailable.
* Raw credential values are rejected from `config.yaml` schema fields (only `env:`, `keychain:`, or `file:` references permitted) and stripped from all exports and spawned processes that do not declare them in `permissions.credentials` (`SEC-04`).

## Links & Open Items

* Resolves: `OQ-08`
* Implemented by: [`reference/configuration.md`](../reference/configuration.md), [`reference/schemas/global-config.v1.schema.json`](../reference/schemas/global-config.v1.schema.json)
* Related: [ADR-0005](./0005-workspace-isolation-and-security-boundary.md), [ADR-0009](./0009-platform-v1-scope-and-adapter-priority.md), [ADR-0010](./0010-agent-bundle-format.md), [ADR-0014](./0014-durable-storage-and-artifact-layout.md)
