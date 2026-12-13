# Local Telemetry & Native Evaluation Reference (v1)

**Status:** Draft v1 (Active Reference)  
**API Version:** `lattice.dev/v1` (`kind: EvaluationPolicy`)  
**Machine-Readable Schema:** [`schemas/evaluation-policy.v1.schema.json`](./schemas/evaluation-policy.v1.schema.json) (JSON Schema Draft 2020-12)  
**Governing ADRs:** [ADR-0002](../decisions/0002-predefined-versioned-bundles.md), [ADR-0007](../decisions/0007-optional-memory-telemetry-and-evaluation.md), [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md), [ADR-0014](../decisions/0014-durable-storage-and-artifact-layout.md), [ADR-0017](../decisions/0017-telemetry-and-evaluation-guardrails.md)

---

## 1. Local OpenTelemetry Span & Event Taxonomy

Lattice persists OpenTelemetry-compatible spans and events locally in `local_traces` ([`storage-schema.md`](./storage-schema.md)) with zero hosted backend required (`CON-10`, `AT-09`). Post-v1 opt-in OTLP export (e.g., Langfuse) forwards the exact same spans after applying the Secret Redactor (`SEC-04`).

### 1.1 Canonical Required Attributes

Every span and event emitted by the daemon carries consistent correlation tags:

| Attribute Key | Type | Scope / Notes |
| --- | --- | --- |
| `lattice.bundle_id` | String | Immutable Agent Bundle ID (e.g., `lattice.coding-pcr`). |
| `lattice.bundle_version` | String | Exact pinned SemVer version of the Bundle Run (`CON-06`). |
| `lattice.run_id` | String | Active Bundle Run ID (nested child runs also carry `lattice.parent_run_id`). |
| `lattice.step_id` | String (nullable) | Active step ID (`graph.steps.<step_id>`). |
| `lattice.seat_id` | String (nullable) | Logical Seat ID (`CON-08`). |
| `lattice.agent` | String (nullable) | Harness + role identifier (e.g., `codex:coder`, `opencode:reviewer`). |
| `lattice.correlation_id` | String | Causal correlation ID linking mailbox messages, clarifications, escalations, and steps. |

### 1.2 Standard Span Names

| Span Name | `kind` | Parent Span | Key Metrics / Attributes |
| --- | --- | --- | --- |
| `lattice.bundle.run` | `bundle` | Root (or parent `lattice.step.execute` if nested) | Final run status, `pinned_version`, total `latency_ms`, escalation count. |
| `lattice.step.execute` | `step` | `lattice.bundle.run` | `step_kind` (`agent` \| `bundle` \| `parallel`), `attempt_count`, validation outcome, transition edge taken. |
| `lattice.agent.invoke` | `agent` | `lattice.step.execute` | `harness`, `execution_mode`, `fidelity_tier` (on swap), `latency_ms`, `input_tokens`, `output_tokens`, `cost_usd`. |
| `lattice.coordinator.judge` | `runtime` | `lattice.bundle.run` | Trigger event (`clarification` \| `exhausted_cycle` \| `child_escalation`), decision (`answered` \| `bubbled`). |
| `lattice.mailbox.deliver` | `message` | Triggering span | `message_id`, `message_type`, `source_seat_id`, `destination_seat_id`, `delivery_status`. |
| `lattice.evaluation.run` | `evaluation` | Root | Target `(bundle_id, baseline_version)`, candidate version, replay results, disposition (`recommended` \| `approval_requested` \| `auto_applied` \| `rejected_by_guardrail`). |

### 1.3 Metric Honesty Invariant (`CONV-02`)

`latency_ms`, `input_tokens`, `output_tokens`, and `cost_usd` are nullable. When a harness adapter does not report a metric (`adapter_capabilities.metrics.<m> == false`), the field **must** be persisted as `NULL` (`unknown`) — never estimated, zero-filled, or fabricated.

---

## 2. Native Evaluation Bundle (`AT-09`)

Evaluation runs as a standard **Lattice Agent Bundle** using the exact same Execution Engine, Seat, durable outbox, and version pinning primitives (`ADR-0007`). It is triggered manually or on the user-configured schedule in `config.yaml` (`evaluation.schedule`).

### Evaluation Loop Flow

1. **Inspect Local Data:** Query completed/failed `bundle_runs`, `local_traces`, `transcript_entries`, `approvals_and_escalations`, and `step_cycle_counters` for the target `bundle_id` (zero hosted backend required).
2. **Diagnose & Propose:** Identify failure patterns, repeated review rejections, stalled steps, or avoidable escalations and synthesize a concrete candidate YAML diff + rationale artifact.
3. **Classify Mutation Tier (`SEC-03`):** The deterministic **Guardrail Diff Verifier** inspects the structural YAML diff against the 3 mutation tiers below.
4. **Gate & Apply:**
   - If the policy autonomy level is `recommend` -> persist recommendation artifact only.
   - If `request_approval` (or if the diff touches any Tier 2 approval-only field, or if no replay fixtures exist) -> create a durable `approval` record surfaced in the TUI/Orchestrator.
   - If `auto_apply_permitted` AND all diff paths are Tier 1 AND replay fixtures exist -> execute the **Baseline Replay Non-Regression Gate** ([§3](#3-baseline-replay-non-regression-gate)). On pass, publish a **new immutable SemVer version** in the Bundle Registry (`CON-06`) and retain rollback to the prior version.

---

## 3. Baseline Replay Non-Regression Gate (`ADR-0017`)

Every `auto_apply_permitted` candidate must pass **all four deterministic gates** before publishing a new Agent Bundle version:

| Gate | Requirement | On Failure |
| --- | --- | --- |
| **1. Schema & Graph Validity** | Candidate passes Stage 1 (`agent-bundle.v1.schema.json`) and Stage 2 (`VAL-01`–`VAL-06`) validation. | Reject candidate |
| **2. Guardrail Diff Check (`SEC-03`)** | Every changed YAML path belongs to **Tier 1 (Auto-Apply Permitted)**; zero Tier 2 or Tier 3 paths touched. | Tier 2 -> downgrade to `request_approval`; Tier 3 -> hard reject + audit trace |
| **3. Replay Fixture Execution** | Run the target bundle's declared regression fixture suite (`fixtures`) against both the pinned **baseline** version and the **candidate** version in isolated replay workspaces. | If no fixtures declared -> downgrade to `request_approval` |
| **4. Non-Regression Thresholds** | Across the replay suite: `candidate.completion_rate >= baseline.completion_rate`, `candidate.failure_rate <= baseline.failure_rate`, `candidate.escalation_rate <= baseline.escalation_rate`, plus any stricter policy thresholds (e.g., `min_completion_delta`, `max_latency_regression_pct`). | Reject candidate; keep baseline active |

---

## 4. Tiered Evaluator Mutation Guardrails (`SEC-03`)

Enforced deterministically by the Execution Engine on the parsed YAML AST diff before Registry admission — never delegated to LLM prompt compliance:

| Tier | Permitted Paths | Allowed Disposition |
| --- | --- | --- |
| **Tier 1: Auto-Apply Permitted** *(subject to Replay Gate)* | `roles.<id>.instructions`, `graph.steps.<id>.instructions`, `graph.steps.<id>.completion_criteria`, `discovery.invocation_criteria`, `discovery.examples`, `escalation_policy.instructions` (text only), `graph.steps.<id>.validation.checks` / `criteria`, and bounded `retry.max_attempts` / guarded `max_iterations` within policy ceilings. | `recommend`, `request_approval`, or `auto_apply_permitted` (only after passing all 4 gates). |
| **Tier 2: Human Approval Required** | Adding/removing/rewiring `graph.steps` or `parallel` branches, changing `graph.entry`, updating nested `bundle_ref`, or changing `roles.<id>.harness` / `roles.<id>.model`. | `recommend` or `request_approval` only (never auto-applied). |
| **Tier 3: Permanently Forbidden (`SEC-03`)** | Any change to `roles.<id>.permissions` (`filesystem`, `network`, `credentials`, `sandbox`), adding entries to `roles.<id>.tools`, changing `workspaces.allow_auto_merge_to_user_branch`, or modifying the Evaluator's own `EvaluationPolicy`, `autonomy`, or guardrail rules. | **Hard rejected** by the Execution Engine regardless of policy or prompt. |

---

## 5. Versioning & Rollback (`CON-06`, `ADR-0007`)

- Published improvements increment the bundle's SemVer version (default: patch bump for Tier 1 wording/threshold tweaks, minor bump for Tier 2 approved structural edits).
- Active Bundle Runs remain pinned to their original version (`AT-07`).
- Rolling back sets the Bundle Registry's default/active pointer back to any prior immutable version without deleting audit traces or artifacts.

---

## 6. Validated Schema & Example

- [`schemas/evaluation-policy.v1.schema.json`](./schemas/evaluation-policy.v1.schema.json) — Draft 2020-12 JSON Schema for `EvaluationPolicy` YAML definitions enforcing `SEC-03` invariants.
- [`examples/evaluation-policy.v1.yaml`](./examples/evaluation-policy.v1.yaml) — Validated sample evaluation policy targeting `lattice.coding-pcr` with replay fixtures and tiered mutation bounds.
