---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §10-11]
---

# ADR-0007: Always-On Local Transcripts/Traces, Opt-In Memory/OTLP, and Native Evaluation

## Context and Problem Statement

Lattice needs observability, searchable history, and continuous Agent Bundle improvement without violating its local-first principle (`CON-01`) or allowing automated self-improvement to silently expand its own permissions or destabilize active runs.

## Considered Options

1. **Always-on local transcripts/keyword search and local OpenTelemetry traces + opt-in semantic memory and OTLP export + native bounded Evaluation Agent Bundle**
2. **Mandatory hosted observability / external semantic memory service**
3. **Special-cased non-Agent Bundle evaluation daemon with unrestricted edit privileges**

## Decision Outcome

Chosen option: **1. Local-first baseline (transcripts + keyword search + local OTel traces) with strictly opt-in semantic memory/OTLP export and a native bounded Evaluation Agent Bundle**, because core execution and local evaluation stay completely self-contained (`AT-08`, `AT-09`) while supporting richer memory and external telemetry when desired.

### Consequences

* **Good**, because disabling semantic memory and remote telemetry never affects bundle execution, crash recovery, or local evaluation (`CON-10`).
* **Good**, because implementing Evaluation as a native Lattice Agent Bundle reuses the exact same step contracts, seats, versioning, and rollback mechanisms.
* **Good**, because consistent tagging (`bundle_id`, `bundle_version`, `run_id`, `seat_id`, `agent`, `correlation_id`) unifies local and exported traces while leaving unavailable harness metrics explicitly `unknown` (`CONV-02`).
* **Bad / Trade-off**, because semantic memory consolidation/retention policies (`OQ-10`) and concrete evaluation validation metrics/thresholds (`OQ-11`) still require design.

### Invariants Enforced

* `CON-10`: Semantic memory is derived knowledge only; disabling it or OTLP export must not break execution or recovery.
* `SEC-03`: The Evaluator publishes new bundle versions with rollback, operates strictly within its natural-language evaluation policy/autonomy level (recommend / request approval / permitted auto-apply after validation), and **cannot expand its own authority**.
* `CONV-02`: Unavailable harness metrics remain `unknown` rather than estimated or fabricated.

## Links & Open Items

* [08. Crosscutting Concepts (§8.7–8.8 Memory, Observability & Evaluation)](../architecture/08_crosscutting_concepts.md)
* Open: `OQ-10` (memory retention & `Mem0` evaluation), `OQ-11` (evaluation metrics & validation thresholds)
