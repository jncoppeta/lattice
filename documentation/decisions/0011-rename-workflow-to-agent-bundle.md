---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User terminology decision]
---

# ADR-0011: Canonical Terminology — Rename Workflow to Agent Bundle

## Context and Problem Statement

The frozen v0.1 source documents (`documentation/sources/design_decisions.pdf` and `documentation/sources/system_architecture.pdf`) used the generic term **"workflow"** to describe Lattice's packaged, discoverable, versioned multi-agent execution definitions. Because Lattice packages roles, step contracts, workspace rules, validation, and escalation policies into shareable, reusable units selected by the Orchestrator, the term **"Agent Bundle"** better reflects what users author, version, exchange, and run.

## Considered Options

1. **Full canonical rename across all living documentation, ADRs, and schemas** (preserving `sources/` PDFs untouched as historical v0.1 baselines)
2. **Rename only the definition artifact (`Agent Bundle`), keeping `Workflow Run` and `Workflow Engine`**
3. **Keep "workflow" everywhere**

## Decision Outcome

Chosen option: **1. Full canonical rename across all living documentation, ADRs, and schemas**.

### Canonical Terminology Mapping

| Legacy Term (v0.1 PDFs in `sources/`) | Canonical Lattice Term |
| --- | --- |
| Workflow / Workflow Definition | **Agent Bundle** (or **Bundle Definition**) |
| Workflow Run | **Bundle Run** |
| Workflow Registry | **Bundle Registry** |
| Workflow Engine | **Execution Engine** (or **Runtime**) |
| Nested Workflow | **Nested Agent Bundle** (or **Nested Bundle**) |
| `workflow-schema.md` | **`agent-bundle-schema.md`** |
| `workflow_definition` / `workflow_version` (tags) | **`bundle_id` / `bundle_version`** |

### Consequences

* **Good**, because every layer of the system (CLI, YAML schema, Bundle Registry, Execution Engine, telemetry tags, and TUI Bundle Graph) uses one consistent domain vocabulary with zero split between "bundle" and "workflow".
* **Good**, because the original PDFs in `documentation/sources/` remain preserved verbatim for historical provenance while `12_glossary.md` documents the rename cleanly.
* **Bad / Trade-off**, because readers comparing `sources/*.pdf` against living docs must map "workflow" -> "Agent Bundle" (explicitly documented in `documentation/README.md` and `12_glossary.md`).

### Invariants Enforced

* All new code, schemas, telemetry tags, CLI commands, and living documentation must use **Agent Bundle**, **Bundle Run**, **Bundle Registry**, and **Execution Engine** — not "workflow" as a domain entity name.
* `documentation/sources/design_decisions.pdf` and `documentation/sources/system_architecture.pdf` remain unmodified historical inputs.

## Links & Open Items

* Updates: [12. Glossary](../architecture/12_glossary.md), [README.md](../README.md), [ADR-0002](./0002-predefined-versioned-bundles.md), [ADR-0010](./0010-agent-bundle-format.md), [AGENTS.md](../../AGENTS.md)
