---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [design_decisions.pdf, system_architecture.pdf §3-5]
---

# ADR-0004: Deterministic Event-Driven Runtime with Orchestrator and Dormant Coordinator

## Context and Problem Statement

Multi-agent systems that continuously poll agent output with supervisor LLMs waste tokens, add latency, and blur responsibility between deterministic bundle state transitions and judgment calls. Conversely, purely rigid scripts cannot resolve mid-run ambiguities or escalate cleanly to the user.

## Considered Options

1. **Deterministic event-driven Runtime + computational watchdogs + dormant per-run Coordinator + user-facing Orchestrator**
2. **Continuous LLM supervisor loop polling agent transcripts**
3. **Direct user-to-worker escalation without a per-run Coordinator**

## Decision Outcome

Chosen option: **1. Deterministic event-driven Runtime + computational watchdogs + dormant Coordinator + Orchestrator**, because routine execution and stall detection stay fast, predictable, and zero-token, while LLM judgment activates only when a meaningful event occurs.

### Consequences

* **Good**, because no tokens are wasted on routine polling; computational watchdogs detect stalls and process failures without model inference (`CON-04`).
* **Good**, because the per-run Coordinator resolves routine clarifications within the Agent Bundle's natural-language escalation policy and escalates to the Orchestrator/user only when necessary (`AT-06`).
* **Good**, because the Orchestrator stays concise and conversational, receiving summaries and artifact links instead of raw noisy transcripts (which remain inspectable on demand).
* **Bad / Trade-off**, because event boundaries, clarification protocols, and escalation routing must be cleanly structured via durable mailboxes.

### Invariants Enforced

* `CON-04`: Deterministic event-driven execution with computational watchdogs; no continuous LLM polling.
* `SEC-02`: Natural-language escalation policy guides Coordinator judgment only; it cannot grant additional runtime permissions.

## Links & Open Items

* [06. Runtime View](../architecture/06_runtime_view.md)
* [ADR-0005](./0005-workspace-isolation-and-security-boundary.md)
* Open: `OQ-06` (nested Agent Bundle Coordinator & escalation propagation)
