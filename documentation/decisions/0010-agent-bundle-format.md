---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decision Q5, system_architecture.pdf §4 §12-13]
---

# ADR-0010: YAML Backed by a Strict JSON Schema for Agent Bundles

## Context and Problem Statement

Lattice Agent Bundles must be human-authorable, shareable, versioned artifacts (`ADR-0002`) containing structured step contracts (inputs, outputs, transitions, retries, workspace rules, validation) alongside multi-line natural-language descriptions, agent instructions, and escalation policies (`OQ-05`). They must also be machine-validated strictly before registration or execution, and safely produced/updated as new versions by the native Evaluation Agent Bundle.

## Considered Options

1. **YAML backed by a strict JSON Schema**
2. **TOML backed by a strict schema**
3. **JSON + JSON Schema**
4. **Custom DSL / KDL**

## Decision Outcome

Chosen option: **1. YAML backed by a strict JSON Schema**, because YAML gives clean readability for multi-line prompts, descriptions, and natural-language escalation policies while strict JSON Schema validation prevents structural ambiguity, enforces required step contract fields, and enables tooling/IDE validation and automated verification of Evaluator-generated bundle versions.

### Consequences

* **Good**, because multi-line natural-language fields (discovery criteria, step prompts, escalation policies, evaluation policies) remain clean and readable without escape-character noise.
* **Good**, because a versioned JSON Schema serves as the single authoritative structural contract for both human-authored Agent Bundles and Evaluator-proposed bundle updates (`ADR-0007`).
* **Good**, because YAML parses cleanly into JSON-compatible data models, keeping serialization, hashing/pinning, and storage straightforward.
* **Bad / Trade-off**, because YAML has well-known edge cases (e.g., implicit type coercion in YAML 1.1 like `yes`/`no` or unquoted version numbers); Lattice must enforce **YAML 1.2 core schema** semantics and reject ambiguous/unknown fields via strict JSON Schema (`additionalProperties: false` where appropriate).

### Invariants Enforced

* Every Agent Bundle must pass strict JSON Schema validation against the active bundle schema version before being admitted into the Registry or executed by the Runtime.
* Schema parsing must enforce YAML 1.2 typing rules (no YAML 1.1 boolean/sexagesimal coercion hazards).

## Links & Open Items

* Resolves: `OQ-05`
* Related: [ADR-0002](./0002-predefined-versioned-bundles.md), [ADR-0011](./0011-rename-workflow-to-agent-bundle.md), [ADR-0012](./0012-nested-bundle-semantics-and-step-graph.md), [08. Crosscutting Concepts](../architecture/08_crosscutting_concepts.md), [`reference/agent-bundle-schema.md`](../reference/agent-bundle-schema.md)
