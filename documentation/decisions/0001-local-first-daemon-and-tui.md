---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §1-2 §7]
---

# ADR-0001: Local-First Authoritative Daemon and Separate Detachable TUI

## Context and Problem Statement

Agent Bundles run over long periods and need reliable local execution without requiring Docker/Kubernetes, external database servers, or a hosted control plane. Users also need to open, inspect, detach from, and reconnect to terminal panes without killing running agent work.

## Considered Options

1. **Native local background daemon (authoritative) + separate detachable TUI client over a local socket API**
2. **Single monolithic interactive TUI process** (closing terminal kills or suspends Agent Bundles)
3. **Containerized / client-server control plane with external database server**

## Decision Outcome

Chosen option: **1. Native local background daemon + separate detachable TUI client**, because it guarantees uninterrupted execution across TUI disconnects (`AT-02`), keeps local operational overhead minimal, and establishes a single authoritative owner for state, scheduling, messaging, and recovery.

### Consequences

* **Good**, because closing or crashing the TUI never interrupts active agent PTYs or Bundle Runs.
* **Good**, because Lattice works completely offline with local models and zero external services; remote model inference, backups, and telemetry are opt-in.
* **Bad / Trade-off**, because separating daemon and client requires a clean local socket IPC protocol, process lifecycle management, and terminal screen-state streaming.

### Invariants Enforced

* `CON-01`: No mandatory containers, external DB server, or hosted control plane.
* `CON-02`: The daemon is authoritative; terminal rendering and inference are never sources of execution truth.
* `CON-03`: Detaching or reattaching the TUI must not interrupt running work.

## Links & Open Items

* [05. Building Block View](../architecture/05_building_block_view.md)
* [07. Deployment View](../architecture/07_deployment_view.md)
* Open: `OQ-01` (terminal stack validation), `OQ-04` (local socket schema/auth), `OQ-12` (OS matrix)
