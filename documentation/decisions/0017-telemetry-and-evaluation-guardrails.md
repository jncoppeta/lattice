---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decisions on OQ-11, design_decisions.pdf, system_architecture.pdf §11 §13]
---

# ADR-0017: Local OpenTelemetry Taxonomy, Baseline Replay Gates, and Tiered Evaluator Guardrails

## Context and Problem Statement

Lattice instruments runtime execution, Agent Bundles, Seats, and messaging with local OpenTelemetry-compatible traces (`AT-09`, `ADR-0007`) and runs continuous improvement as a native **Evaluation Agent Bundle** governed by a natural-language evaluation policy and autonomy levels (`recommend`, `request_approval`, `auto_apply_permitted`). Finalizing `reference/telemetry-and-eval.md` (`OQ-11`) required settling:

1. Concrete metrics and validation gates required before an `auto_apply_permitted` Evaluator may publish a new Agent Bundle version.
2. Hard structural mutation boundaries enforcing `SEC-03` ("Evaluator cannot expand its own authority").

## Considered Options

- **Validation Gate:** **Deterministic baseline replay + non-regression gate** vs. restrict v1 to `recommend`/`request_approval` only vs. LLM-as-judge trace critique without replay.
- **Mutation Boundaries:** **Tiered guardrails (auto-apply text/validation/bounded retries; human approval for graph topology & model/harness swaps; hard-block permissions/sandbox/credentials/Evaluator authority)** vs. broad non-security auto-apply vs. text-only auto-apply.

## Decision Outcome

1. **Deterministic Baseline Replay & Non-Regression Gate (`OQ-11` resolved):**
   - Before publishing an `auto_apply_permitted` candidate version of an Agent Bundle, the deterministic Evaluation gate must pass **all** checks:
     1. Candidate passes Stage 1 (JSON Schema) and Stage 2 (`VAL-01`–`VAL-06`) validation.
     2. Candidate passes the **AST/diff Guardrail Verifier** confirming zero forbidden or approval-only mutations (`SEC-03`).
     3. Candidate runs against the bundle's declared **baseline replay regression fixture suite** alongside the pinned baseline version, requiring:
        - `candidate.completion_rate >= baseline.completion_rate` (no completion regression)
        - `candidate.failure_rate <= baseline.failure_rate` and `candidate.escalation_rate <= baseline.escalation_rate`
        - Any additional bundle-specific metric thresholds declared in the evaluation policy.
   - Publishing always creates a **new immutable SemVer version** in the Bundle Registry while retaining instant rollback to the prior version (`CON-06`, `ADR-0007`). Active runs remain pinned to their starting version (`AT-07`).
2. **Tiered Evaluator Mutation Guardrails (`SEC-03` enforced deterministically):**
   - **Auto-apply permitted (after replay gate passes):** `roles.*.instructions`, `graph.steps.*.instructions`, `graph.steps.*.completion_criteria`, `discovery.invocation_criteria`, `discovery.examples`, `escalation_policy.instructions` (text only), `validation.checks` / `validation.criteria`, and bounded adjustments to `retry.max_attempts` / guarded `max_iterations` within policy-defined ceilings.
   - **Always requires `request_approval` (human sign-off):** Changes to `graph.steps` topology (adding/removing/rewiring steps or `parallel` branches), nested `bundle_ref` versions, or `roles.*.harness` / `roles.*.model`.
   - **Permanently forbidden (`SEC-03` hard block, rejected even with approval via Evaluator):** Any mutation to `roles.*.permissions` (`filesystem`, `network`, `credentials`, `sandbox`), `roles.*.tools` additions, `workspaces.allow_auto_merge_to_user_branch`, or the Evaluator's own evaluation policy, autonomy ceiling, or guardrail rules.

### Consequences

* **Good**, because automated bundle improvement is verifiable and regression-tested using purely local traces and replay fixtures with zero hosted backend (`AT-09`).
* **Good**, because deterministic AST/diff enforcement guarantees `SEC-03` structurally rather than relying on the Evaluator LLM to obey prompt instructions.
* **Good**, because instant version rollback protects operators if real-world behavior diverges from replay fixtures.
* **Bad / Trade-off**, because enabling `auto_apply_permitted` for a bundle requires authoring a replay fixture suite for that bundle (bundles without fixtures automatically downgrade to `request_approval` or `recommend`).

### Invariants Enforced

* Missing replay fixtures automatically block `auto_apply_permitted` and downgrade proposals to `request_approval` or `recommend`.
* Guardrail diff enforcement runs deterministically in the Execution Engine before Registry admission; forbidden mutations are rejected outright (`SEC-03`).
* Unavailable harness telemetry metrics remain `null` (`unknown`) in local traces and evaluation reports (`CONV-02`).

## Links & Open Items

* Resolves: `OQ-11`
* Implemented by: [`reference/telemetry-and-eval.md`](../reference/telemetry-and-eval.md), [`reference/schemas/evaluation-policy.v1.schema.json`](../reference/schemas/evaluation-policy.v1.schema.json)
* Related: [ADR-0002](./0002-predefined-versioned-bundles.md), [ADR-0007](./0007-optional-memory-telemetry-and-evaluation.md), [ADR-0014](./0014-durable-storage-and-artifact-layout.md), [ADR-0016](./0016-worktree-sandboxing-config-and-secrets.md)
