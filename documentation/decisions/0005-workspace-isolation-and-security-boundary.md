---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §9]
---

# ADR-0005: Per-Agent Git Worktrees and Independent Security Boundaries

## Context and Problem Statement

Concurrent coding agents working in the same repository directory corrupt each other's working tree and git index. At the same time, read-only troubleshooting Agent Bundles need fast access to shared repositories/logs without worktree overhead, and filesystem isolation alone does not constitute a security boundary.

## Considered Options

1. **Configurable per-Agent Bundle workspace access: isolated Git worktree per code-modifying agent, shared read-only sources for investigation, per-run artifact storage, and independent runtime permissions + optional sandboxing**
2. **Single shared repository directory with coarse locking**
3. **Mandatory containers for every agent step**

## Decision Outcome

Chosen option: **1. Per-agent Git worktrees + configurable shared read-only access + independent runtime security enforcement**, because it enables conflict-free concurrent coding (`AT-05`) while staying local-first (`CON-01`) and preventing confusion between edit isolation and security enforcement.

### Consequences

* **Good**, because concurrent code-modifying agents never clobber one another's working trees; handoffs explicitly identify commits or patches for controlled integration and conflict handling.
* **Good**, because read-only investigation steps can inspect shared repositories, logs, and data directly.
* **Good**, because every Bundle Run gets durable per-run artifact storage for plans, logs, patches, and test outputs.
* **Bad / Trade-off**, because Git worktree lifecycle management, merge/conflict resolution, and OS-level optional sandboxing still need concrete design (`OQ-08`).

### Invariants Enforced

* `SEC-01`: Git worktrees isolate edits, not security. Filesystem, tool, and credential permissions must be enforced separately (with optional sandboxing).
* `SEC-02`: Natural-language escalation policies guide judgment only and cannot grant additional runtime permissions.
* `SEC-04`: Remote endpoints are opt-in; secrets are stored separately and redacted from exported telemetry and backups.

## Links & Open Items

* [08. Crosscutting Concepts (§8.5 Workspace Isolation & Security)](../architecture/08_crosscutting_concepts.md)
* Open: `OQ-08` (worktree merge/integration strategy, conflict handling, optional sandboxing)
