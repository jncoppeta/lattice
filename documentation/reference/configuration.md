# Configuration, Workspaces, Sandboxing & Secrets Reference (v1)

**Status:** Draft v1 (Active Reference)  
**API Version:** `lattice.dev/v1` (`kind: GlobalConfig`)  
**Machine-Readable Schema:** [`schemas/global-config.v1.schema.json`](./schemas/global-config.v1.schema.json) (JSON Schema Draft 2020-12)  
**Governing ADRs:** [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md), [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md), [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0010](../decisions/0010-agent-bundle-format.md), [ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md), [ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md)

---

## 1. Global Configuration File & Precedence

Lattice separates configuration cleanly into two layers (`system_architecture.pdf` §12):

1. **Global Configuration (`config.yaml`):** Host-level paths, adapters & defaults, model endpoints, workspace/sandbox policy, telemetry, evaluation scheduling, and opt-in post-v1 modules (semantic memory, remote backup).
2. **Bundle Configuration (`*.bundle.yaml`):** Per-bundle discovery, roles, contracts, workspace access, and escalation policy (see [`agent-bundle-schema.md`](./agent-bundle-schema.md)).

### Default Global Config Paths (Linux & macOS)

| Platform | Default Path (`$LATTICE_CONFIG` overrides) | File Mode |
| --- | --- | --- |
| **Linux** | `$XDG_CONFIG_HOME/lattice/config.yaml` (fallback: `~/.config/lattice/config.yaml`) | `0600` |
| **macOS** | `~/Library/Application Support/Lattice/config.yaml` | `0600` |

**Parsing & Validation:** Parsed strictly under **YAML 1.2 Core Schema** and validated against [`schemas/global-config.v1.schema.json`](./schemas/global-config.v1.schema.json) on daemon startup. Invalid configuration causes a fast fail with clear diagnostic paths rather than silent fallback.

**Precedence (highest to lowest):**
1. Explicit CLI flags / environment overrides (`LATTICE_CONFIG`, `LATTICE_DATA_DIR`, `LATTICE_RUNTIME_DIR`).
2. `config.yaml` settings.
3. Built-in safe local-first defaults (all remote endpoints, semantic memory, remote backup, and OTLP export **disabled by default** per `CON-10`, `SEC-04`, `AT-08`).

---

## 2. Top-Level Global Configuration Sections

| Section | Required | Controls |
| --- | --- | --- |
| `storage` | Yes | `data_dir`, `runtime_dir`, pre-migration backup directory, artifact size limits, worktree root. |
| `adapters` | Yes | Default harness (`codex` \| `opencode`), default execution mode (`interactive_pty` \| `structured_stream`), per-harness binary paths & settings, external plugin registrations (`ADR-0015`). |
| `models` | Yes | Local and opt-in remote model endpoint definitions (base URLs, provider kind, `api_key_ref` secret reference, default Orchestrator & Coordinator models). |
| `workspaces` | Yes | Git worktree branch prefix (`lattice`), cleanup retention policy (`keep_on_failure` \| `manual` \| `prune_on_complete`), and OS sandboxing policy (`default_sandbox`, Linux/macOS backend paths). |
| `secrets` | Yes | Configured secret provider backends (`env`, `keychain`, `file` with `0600` path) and redaction policy. |
| `telemetry` | Yes | Local trace persistence (`enabled: true` by default for `AT-09`), trace retention, and post-v1 opt-in OTLP export (`enabled: false` by default). |
| `evaluation` | Yes | Native Evaluation Bundle schedule (`cron` or `manual`), default autonomy ceiling (`recommend` \| `request_approval` \| `auto_apply_permitted`), and baseline reference (`OQ-11`). |
| `memory` *(Post-v1)* | No | Opt-in semantic memory configuration (`enabled: false` by default; `AT-08`). |
| `replication` *(Post-v1)* | No | Opt-in single-writer remote backup (e.g., S3; `enabled: false` by default; `AT-08`). |

*Note:* Resource governance enforcement fields (budgets, cost caps, concurrency limits, hard execution timeouts) are explicitly deferred per `design_decisions.pdf` and omitted from v1 config schema.

---

## 3. Git Worktree Isolation & Integration Contract (`AT-05`, `ADR-0016`)

For every step declaring `workspace.mode: isolated_worktree`:

1. **Provisioning:** Before launching the Agent Instance, the daemon creates a dedicated Git worktree at `<data_dir>/worktrees/<run_id>/<seat_id>` on a fresh branch named `lattice/<run_id>/<seat_id>` branched from the repository's pinned base ref.
2. **Concurrent Safety (`AT-05`):** Concurrent branches inside a `parallel` step always receive distinct `<seat_id>` directories and branches — never sharing a working tree or `.git/index`.
3. **Explicit Handoff:** On step completion, the Seat emits a commit SHA (`git_commit_or_patch`) or exported `.patch` artifact inside `<data_dir>/runs/<run_id>/artifacts/`.
4. **Non-Destructive Integration Policy (`ADR-0016`):**
   - Lattice **never** silently merges, rebases, or checks out onto the user's active repository branch.
   - Integration happens only via an explicit downstream step (e.g., an integrator role), Coordinator judgment within policy, or explicit user approval.
   - If integrating two concurrent Seat branches encounters a Git merge conflict, the Execution Engine surfaces conflict metadata and routes explicitly to conflict resolution / escalation rather than dropping edits.
5. **Cleanup & Retention:** Worktrees on failed or escalated runs are retained by default (`keep_on_failure`) so operators and future agents can inspect diffs directly; completed worktrees are pruned only per `workspaces.cleanup_policy` once handoff commits/patches are durably persisted.

---

## 4. Layered OS Sandboxing Contract (Linux & macOS — `SEC-01`, `ADR-0016`)

Worktrees isolate Git edits, **not** security (`SEC-01`). Every agent step enforces three independent layers:

| Layer | Always Active? | Mechanism |
| --- | --- | --- |
| **1. Lattice Permission & Env Guard** | **Yes** | Enforces role `tools` allowlist, scrubs `control.token` and undeclared secrets (`SEC-04`), scopes `seat_token` strictly to `(run_id, seat_id, instance_id)` (`ADR-0013`). |
| **2. Native Container-Free OS Sandbox** | Per role `permissions.sandbox` | **Linux:** `bubblewrap` (`bwrap`) mount/network namespaces + Landlock LSM filesystem confinement. **macOS:** Seatbelt (`sandbox-exec`) generated profile restricting writable paths to `LATTICE_WORKTREE_DIR` + `LATTICE_ARTIFACTS_DIR` + `/tmp` and enforcing `permissions.network`. |
| **3. Harness Sandbox Passthrough** | Best-effort when supported | Passes native harness sandbox flags (e.g., Codex `-s read-only` / `-s workspace-write`) when `adapter_capabilities.sandbox_passthrough == true`. |

### `permissions.sandbox` Modes

| Mode | Runtime Behavior |
| --- | --- |
| `strict` | **Fail-closed (`ADR-0016`):** Requires active native OS sandboxing (`bwrap`/Landlock on Linux or Seatbelt on macOS) enforcing `filesystem` and `network` permissions. If unavailable, refuse to spawn the Agent Instance and emit step failure. |
| `default` | Applies native OS sandboxing when available on the host; falls back with an explicit warning trace event to Layer 1 + Layer 3 if OS sandbox tooling is absent. |
| `none` | Runs with Layer 1 (Lattice permission & env scrubbing) only; must be explicitly declared on the role and audited in trace attributes. |

---

## 5. Secret Storage & Export Redaction (`SEC-04`, `ADR-0016`)

Raw secret values are **strictly rejected** from `config.yaml`, Agent Bundles, `lattice.db`, and artifacts. Every secret field (`api_key_ref`, `credentials`, remote backup/OTLP credentials) must match the typed secret reference pattern:

| Reference Prefix | Resolution Backend | Notes |
| --- | --- | --- |
| `env:<VAR_NAME>` | Reads `<VAR_NAME>` from daemon startup environment. | Simplest CI/headless option; stripped from spawned agents unless explicitly allowed by `permissions.credentials`. |
| `keychain:<service>/<account>` | macOS Keychain / Linux Secret Service (`libsecret`). | Preferred interactive workstation option. |
| `file:<secret_name>` | Looks up `<secret_name>` inside a dedicated local `0600` secrets file (stored outside `state/` and `runs/`). | Portable local-first fallback when no desktop keyring daemon is running. |

### Mandatory Redaction Filter (`SEC-04`)

Every resolved secret value (minimum length >= 8 chars) is registered in the daemon's in-memory **Secret Redactor**, which scrubs exact and base64-encoded matches (`[REDACTED:<secret_name>]`) before writing:
- Persisted `transcript_entries` and `local_traces`
- Diagnostic logs and error payloads
- Opt-in OTLP telemetry exports and opt-in remote backups

---

## 6. Validated Schema & Example

- [`schemas/global-config.v1.schema.json`](./schemas/global-config.v1.schema.json) — Draft 2020-12 JSON Schema enforcing typed secret refs and strict configuration keys (`additionalProperties: false`).
- [`examples/config.v1.yaml`](./examples/config.v1.yaml) — Validated local-first v1 `config.yaml` example (Codex + OpenCode, local telemetry enabled, post-v1 Stage 7 opt-in modules disabled).
