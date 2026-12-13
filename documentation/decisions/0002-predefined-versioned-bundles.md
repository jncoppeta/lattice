---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §1 §4]
---

# ADR-0002: Predefined, Versioned Agent Bundles and Explicit Step Execution Contracts

## Context and Problem Statement

Asking an orchestrator LLM to dynamically invent multi-agent plans and wire agents together on every task produces unpredictable behavior, poor repeatability, and makes Agent Bundles hard to share, test, or safely evolve while runs are in progress.

## Considered Options

1. **Discoverable, versioned Agent Bundles with explicit step contracts, selected from a Registry and pinned per run**
2. **Ad-hoc dynamic Agent Bundle assembly by the Orchestrator at runtime**
3. **Mutable Agent Bundles applied immediately to in-flight runs**

## Decision Outcome

Chosen option: **1. Discoverable, versioned Agent Bundles with explicit step contracts**, because it makes Agent Bundles reusable, exchangeable, auditable, and deterministic while supporting single-agent, multi-agent, and nested Agent Bundles through one uniform invocation interface.

### Consequences

* **Good**, because the Orchestrator discovers and invokes Agent Bundles from a Registry instead of guessing internal steps (`CON-05`).
* **Good**, because every step explicitly declares inputs, outputs, handoff/completion criteria, validation (deterministic or explicit reasoning), transitions, retries/loops, workspace requirements, failure behavior, and escalation policy.
* **Good**, because pinning active runs to their starting version (`CON-06`) prevents mid-run breakage when Agent Bundles are edited or improved by the Evaluator (`AT-07`).
* **Bad / Trade-off**, because authoring Agent Bundles requires designing a clear, expressive Agent Bundle format (`OQ-05`) and nested execution semantics (`OQ-06`).

### Invariants Enforced

* `CON-05`: Orchestrator selects Agent Bundles from the Registry; it does not dynamically assemble internal steps.
* `CON-06`: Running Agent Bundles retain their original pinned definition version; edits publish new versions for subsequent runs and retain rollback.
* Single-agent, multi-agent, and nested Agent Bundles share the same invocation contract (`AT-01`).

## Links & Open Items

* [06. Runtime View](../architecture/06_runtime_view.md)
* [08. Crosscutting Concepts](../architecture/08_crosscutting_concepts.md)
* Open: `OQ-05` (Agent Bundle format), `OQ-06` (nested Agent Bundle execution semantics)
