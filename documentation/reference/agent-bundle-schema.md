# Agent Bundle Schema Reference (v1)

**Status:** Draft v1 (Active Reference)  
**API Version:** `lattice.dev/v1`  
**Machine-Readable Schema:** [`schemas/agent-bundle.v1.schema.json`](./schemas/agent-bundle.v1.schema.json) (JSON Schema Draft 2020-12)  
**Governing ADRs:** [ADR-0002](../decisions/0002-predefined-versioned-bundles.md), [ADR-0005](../decisions/0005-workspace-isolation-and-security-boundary.md), [ADR-0010](../decisions/0010-agent-bundle-format.md), [ADR-0011](../decisions/0011-rename-workflow-to-agent-bundle.md), [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)

---

## 1. File Format & Parsing Rules

- **Format:** UTF-8 YAML file (recommended suffix: `*.bundle.yaml`).
- **YAML Semantics:** Parsers **must** apply the **YAML 1.2 Core Schema** (no YAML 1.1 implicit boolean/sexagesimal coercions such as unquoted `yes`/`no`/`on`/`off`).
- **Two-Stage Admission Validation:** Before an Agent Bundle is admitted to the **Bundle Registry** or executed by the **Execution Engine**, it must pass:
  1. **Stage 1 (Structural):** Strict validation against [`schemas/agent-bundle.v1.schema.json`](./schemas/agent-bundle.v1.schema.json) (`additionalProperties: false` on all contract objects).
  2. **Stage 2 (Semantic & Graph):** Static graph, reference, cycle-guard, and security checks defined in [§6 Static Validation Rules](#6-static-validation-rules).

---

## 2. Top-Level Structure

| Field | Required | Type | Description |
| --- | --- | --- | --- |
| `api_version` | Yes | `"lattice.dev/v1"` | Schema version discriminator. |
| `kind` | Yes | `"AgentBundle"` | Resource kind discriminator. |
| `metadata` | Yes | Object | Immutable identity (`id`, `version`), display `name`, `description`, optional `tags`. |
| `discovery` | Yes | Object | Orchestrator selection metadata (`invocation_criteria`, optional `examples`). |
| `inputs` | No | Map\<id, Parameter\> | Typed inputs accepted when starting a Bundle Run (uniform across top-level and nested invocations). |
| `outputs` | No | Map\<id, Parameter\> | Typed outputs and artifact references produced on `$complete`. |
| `workspace` | Yes | Object | Default workspace mode (`none` \| `shared_read_only` \| `isolated_worktree`), artifact store settings, optional handoff policy. |
| `escalation_policy` | Yes | Object | Natural-language Coordinator instructions, optional Coordinator agent override, and `bubble_to_parent` flag. **Cannot declare runtime permissions (`SEC-02`).** |
| `roles` | No* | Map\<role\_id, Role\> | Reusable Agent Definitions (harness, model, instructions, tools, and separate runtime `permissions`). *Required if any `agent` step or `reasoning` validator exists.* |
| `graph` | Yes | Object | Hybrid Named-Step State Machine (`entry` step ID + `steps` map). |

### Identifier & Version Conventions

- **Identifiers (`id`, `role_id`, `step_id`, `branch_id`, parameter keys):** Lowercase kebab/snake slugs matching `^[a-z0-9][a-z0-9_-]{0,63}$` (bundle `metadata.id` also allows `.`, e.g., `lattice.coding-pcr`).
- **Version (`metadata.version`):** Strict SemVer `MAJOR.MINOR.PATCH` (optional prerelease/build suffix). Once published to the Bundle Registry, a `(metadata.id, metadata.version)` pair is immutable (`CON-06`). Edits must publish a new version.

---

## 3. Roles & Separate Security Boundaries

Every `roles.<role_id>` entry separates agent instructions from runtime security enforcement (`SEC-01`, `SEC-02`, `SEC-04`):

```yaml
roles:
  coder:
    description: "Implements changes in an isolated Git worktree and runs targeted tests."
    harness: codex                 # v1 targets: codex, opencode, or "default"
    model: default                 # Resolved from global config if "default" or omitted
    instructions: |
      Implement the approved plan cleanly and produce a commit or patch plus test results.
    tools: [filesystem, git, shell_test]
    permissions:
      filesystem: workspace_write  # artifact_only | read_only | workspace_write
      network: deny                # deny | allow_opt_in_endpoints | allow
      credentials: []              # Named secret refs stored separately; redacted from exports
      sandbox: default             # default | strict | none (OS mechanism TBD in OQ-08)
```

> **Security Invariant (`SEC-01`, `SEC-02`):** `escalation_policy` governs Coordinator judgment only and **cannot** grant tools, filesystem access, network egress, or credentials beyond `roles.<role_id>.permissions`.

---

## 4. Step Graph (`graph`)

`graph` declares an `entry` step ID and a map of named `steps`. Every step ID maps 1:1 to deterministic Execution Engine checkpoints (`CON-07`).

### 4.1 Step Kinds

| `kind` | Purpose | Key Fields |
| --- | --- | --- |
| **`agent`** | Executes an agent role inside a logical Seat. | `role`, optional `seat` (defaults to step ID; reusing the same `seat` key preserves Seat transcript/mailbox/worktree across loop iterations), optional `workspace` override, `inputs`, `outputs`, `instructions`, `completion_criteria`, optional `validation`, optional `retry`, `transitions`. |
| **`bundle`** | Invokes a **Nested Agent Bundle** (`ADR-0012`). | `bundle_ref` (`{ id, version }`), explicit `inputs`, explicit `workspace_bindings` (no implicit write inheritance), `on_parent_cancel: "cascade"`, optional `retry`, `transitions`. |
| **`parallel`** | Runs two or more concurrent branches (`agent` or `bundle`) with deterministic fan-in (`AT-05`). | `failure_mode` (`"fail_fast"` \| `"wait_all"`), `branches` (map of >= 2 branch definitions, each getting its own isolated Seat and isolated Git worktree if code-modifying), optional `outputs`, `transitions`. |

### 4.2 Handoff Validation (`validation`)

An `agent` step (or `agent` branch) may declare an explicit handoff validation contract:

- **Deterministic (`kind: deterministic`):** Runtime-verified computational checks (e.g., `required_artifacts`, `require_git_commit_or_patch`, `command_exit_zero`) executed without invoking an LLM (`CON-04`).
- **Reasoning (`kind: reasoning`):** Explicit review step delegated to a declared `role` with natural-language `criteria` emitting pass or reject feedback.

### 4.3 Transitions, Reserved Terminals & Mandatory Cycle Guards

Each step declares a `transitions` object:

- `on_pass` **(required):** Next step ID, reserved terminal, or guarded transition object.
- `on_reject` *(optional):* Target when validation or review rejects the handoff (e.g., `review -> implement`).
- `on_failure` *(optional, defaults to `$fail`):* Target when a step exhausts retries or a nested bundle fails (`ADR-0012`).

**Reserved Terminal Targets:**

| Target | Execution Engine Behavior |
| --- | --- |
| `$complete` | Marks the Bundle Run `completed`, commits final `outputs` + artifact refs, and returns a concise outcome to the parent step or Orchestrator. |
| `$fail` | Marks the Bundle Run `failed`, preserves transcripts/artifacts, and returns a `failed` outcome to the parent step (if nested) or Orchestrator. |
| `$escalate` | Wakes the run's dormant Coordinator with structured failure/exhaustion context; Coordinator resolves within policy or bubbles up to parent Coordinator -> Orchestrator (`ADR-0012`). |

**Guarded Transition Object (Required on Every Cycle):**

```yaml
on_reject:
  target: implement
  max_iterations: 3          # Integer >= 1, tracked strictly by the Execution Engine
  on_exhausted: $escalate    # $escalate | $fail | <acyclic step_id outside cycle>
```

> **Runtime Counter Invariant (`ADR-0012`):** Iteration counts are incremented and checkpointed strictly by the deterministic Execution Engine in the durable state store — never read from or modified by agent output.

---

## 5. Nested Agent Bundle Semantics (`kind: bundle`)

Per [ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md):

1. **Version Pinning (`CON-06`):** `bundle_ref.version` is resolved and pinned when the parent Bundle Run starts so mid-run edits to the child bundle cannot mutate active runs.
2. **Isolated Coordinator & Bubbling Escalation:** The child Bundle Run instantiates its own dormant Coordinator governed by the child's `escalation_policy`. If the child Coordinator cannot resolve an escalation within policy, it bubbles the escalation to the **parent Coordinator** first, continuing up the ancestor chain before reaching the Orchestrator/user.
3. **Explicit Workspace Binding (`SEC-01`):** A child bundle never implicitly inherits the parent's working tree or write permissions. The parent step explicitly maps target repositories or artifacts via `workspace_bindings`, and the child provisions its own declared workspace mode (e.g., its own isolated Git worktree).
4. **Cascading Cancellation:** Cancelling a parent Bundle Run cascades cancellation to all active child Bundle Runs and persists checkpoints for each.
5. **Parent-Handled Failure:** If a child Bundle Run ends in `failed`, the Execution Engine delivers a `failed` outcome to the parent `bundle` step, which applies its own `retry` and `transitions.on_failure` rules.

---

## 6. Static Validation Rules (Stage 2 Validator)

Because JSON Schema alone cannot validate graph topology or cross-field references, the Registry admission validator **must** enforce all six rules below before accepting a bundle:

| Rule ID | Check | Failure Action |
| --- | --- | --- |
| **VAL-01** | **YAML 1.2 + Draft 2020-12 Schema:** Parse strictly under YAML 1.2 Core Schema and validate against `agent-bundle.v1.schema.json`. | Reject bundle |
| **VAL-02** | **Reference Integrity:** `graph.entry` exists in `graph.steps`; every transition target is a valid `step_id` or reserved terminal (`$complete`, `$fail`, `$escalate`); every `role` exists in `roles`; every `${inputs.*}` / `${steps.<id>.outputs.*}` reference resolves to a declared key. | Reject bundle |
| **VAL-03** | **Reachability & Termination:** Every step in `graph.steps` is reachable from `graph.entry`, and at least one static path reaches `$complete`. | Reject bundle |
| **VAL-04** | **Mandatory Cycle Guards (`ADR-0012`):** Compute strongly connected components / elementary cycles over the directed transition graph. Every cycle must contain at least one guarded transition with `max_iterations >= 1` whose `on_exhausted` target is `$escalate`, `$fail`, or a step outside that cycle. | Reject bundle |
| **VAL-05** | **Parallel Isolation Safety (`AT-05`):** Inside every `parallel` step, all branch `seat` IDs must be distinct, and no two concurrent `isolated_worktree` branches may share a mutable worktree binding. | Reject bundle |
| **VAL-06** | **Nested Reference & Acyclic Composition:** `bundle_ref` must not create an unbounded static self-recursion loop (`A -> A` without an explicit runtime depth/iteration guard). | Reject bundle |

---

## 7. Expression Syntax (v1 Subset)

Input and output bindings support deterministic template interpolation without arbitrary code execution:

- `${inputs.<param_id>}` — Bundle Run input value or artifact/repo reference.
- `${steps.<step_id>.outputs.<output_id>}` — Output emitted by a previously completed step.
- `${steps.<parallel_step_id>.branches.<branch_id>.outputs.<output_id>}` — Output emitted by a specific branch of a completed `parallel` step.
- `${run.id}`, `${run.artifacts_dir}` — Read-only runtime metadata for the active Bundle Run.

---

## 8. TUI Bundle Graph Visualization Contract (`AT-10`)

Every valid Agent Bundle deterministically defines a renderable **Bundle Graph** for the TUI client ([ADR-0012](../decisions/0012-nested-bundle-semantics-and-step-graph.md)):

| Schema Element | Required TUI Bundle Graph Representation |
| --- | --- |
| `graph.steps.<step_id>` | Node showing `title` (or `step_id`), `kind` badge (`AGENT`, `BUNDLE`, `PARALLEL`), assigned `seat` / `role`, and live runtime status (`pending`, `queued`, `running`, `waiting`, `passed`, `rejected`, `failed`, `cancelled`). |
| `transitions.on_pass` | Primary forward edge from source node to target node / `$complete`. |
| `transitions.on_reject` | Distinct loop-back/rejection edge annotated live with `iterations / max_iterations` (e.g., `2/3`). |
| `transitions.on_failure` | Distinct error edge (and active retry badge `attempt k/N` when retrying). |
| `kind: parallel` | Fork/join container displaying all concurrent `branches` simultaneously with per-branch Seat status and isolated worktree indicator. |
| `kind: bundle` | Expandable / drill-down node displaying the child Bundle Run ID, pinned `bundle_ref`, child Coordinator state, and any bubbled escalation indicator. |
| Interactive Navigation | Selecting an `agent` node focuses its persistent Seat pane (live PTY or exited historical transcript); selecting a `bundle` node drills into the child Bundle Graph. |

---

## 9. Validated Reference Examples

- [`examples/single-agent.bundle.yaml`](./examples/single-agent.bundle.yaml) — Minimal single-agent bundle (`AT-01`).
- [`examples/coding.bundle.yaml`](./examples/coding.bundle.yaml) — Planner / Coder / Reviewer bundle with isolated worktree and bounded rejection loop (`AT-01`, `AT-06`).
- [`examples/parallel-coding.bundle.yaml`](./examples/parallel-coding.bundle.yaml) — Concurrent isolated-worktree `parallel` fan-out combined with a Nested Agent Bundle (`AT-05`, `AT-10`).
