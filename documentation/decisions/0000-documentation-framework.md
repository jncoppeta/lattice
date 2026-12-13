---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User documentation requirements]
---

# ADR-0000: Adopt arc42 + MADR 4.0 + C4 (Mermaid) + Diátaxis as Docs-as-Code

## Context and Problem Statement

Lattice needs a durable, industry-standard documentation structure in `documentation/` that serves as the authoritative system "manual" for human engineers and future AI coding agents adding features or changing behavior. The documentation must:

- Represent a complete system architecture blueprint (goals, constraints, scope, building blocks, runtime flows, deployment, cross-cutting concepts, risks, glossary).
- Explicitly separate **accepted architectural invariants** from **proposed implementation choices** and **open/deferred items**.
- Remain natively readable, diffable, and maintainable in Git without requiring a heavy external documentation toolchain or binary diagram files.
- Grow cleanly as implementation adds concrete schemas, API specs, and contributor/agent playbooks.

## Considered Options

1. **Unified Docs-as-Code Stack: arc42 + MADR 4.0 + C4 (Mermaid) + lightweight Diátaxis (`reference/` and `guides/`)**
2. **Diátaxis alone** (Tutorials, How-to, Reference, Explanation)
3. **ISO/IEC/IEEE 42010** formal architecture description
4. **Ad-hoc flat Markdown files**

## Decision Outcome

Chosen option: **1. Unified Docs-as-Code Stack (arc42 + MADR 4.0 + C4 in Mermaid + Diátaxis `reference/` and `guides/`)**, because each standard solves a distinct documentation layer without overlap:

- **arc42** provides the proven 12-section system architecture blueprint (`architecture/01..12`).
- **MADR 4.0** provides YAML-frontmatter decision records (`decisions/`) that explicitly encode `accepted` vs. `proposed` vs. `superseded` status.
- **C4 Model in Mermaid** provides standardized, version-controlled diagrams directly readable by humans and coding agents.
- **Diátaxis (`reference/` and `guides/`)** gives future implementation specs and modification recipes a clean home separate from architectural prose.

### Consequences

* **Good**, because future agents have a predictable file map, explicit authority hierarchy, and clear update checklist.
* **Good**, because plain Markdown + Mermaid aligns with Lattice's local-first, zero-mandatory-infra philosophy while remaining compatible with optional static site generators (`mdBook`, `MkDocs Material`) later.
* **Bad / Trade-off**, because maintainers and agents must keep multiple sections synchronized when architecture changes (mitigated by the maintenance protocol in `documentation/README.md`).

### Invariants Enforced

* Every architectural decision distinguishes `accepted` from `proposed` via MADR frontmatter.
* Original v0.1 source PDFs remain preserved unmodified under `documentation/sources/`.

## Links & Open Items

* [Manual Entrypoint](../README.md)
* [09. Architecture Decisions](../architecture/09_architecture_decisions.md)
