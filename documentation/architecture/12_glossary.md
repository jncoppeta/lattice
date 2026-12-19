# 12. Glossary

Canonical domain vocabulary for **Lattice**, sourced from [system_architecture.pdf](../sources/system_architecture.pdf) §3, [design_decisions.pdf](../sources/design_decisions.pdf), and canonically renamed in [ADR-0011](../decisions/0011-rename-workflow-to-agent-bundle.md) (*frozen v0.1 PDFs in `sources/` use the legacy term "workflow" for what is now **Agent Bundle***). Future agents and contributors must use these exact terms in code, schemas, CLI commands, and documentation to avoid terminology drift.

| Term | Canonical Definition |
| --- | --- |
| **Agent Bundle** | Discoverable, invocable, versioned execution contract authored in YAML 1.2 + strict JSON Schema ([ADR-0010](../decisions/0010-agent-bundle-format.md)) containing one or more agent steps, parallel branches, or nested Agent Bundles. Immutable once pinned to a Bundle Run; edits create new versions. *(Formerly "Workflow Definition" in v0.1 PDFs.)* |
| **Agent Definition** | Declarative configuration specifying an agent's harness, model, instructions, tools, and runtime permissions. |
| **Agent Instance** | A replaceable OS/harness process currently occupying a Seat. May exit, crash, or be swapped without destroying the Seat. |
| **Artifact Store** | Durable local filesystem storage holding large per-run outputs (plans, logs, patches, test results) referenced by structured state records. |
| **Bundle Graph** | The directed step state machine declared by an Agent Bundle (nodes = `agent`/`bundle`/`parallel` steps, edges = transitions with mandatory runtime-enforced `max_iterations` cycle guards), visualized live in the TUI (`AT-10`). |
| **Bundle Registry** | Catalog of discoverable, versioned Agent Bundles along with discovery descriptions, invocation criteria, and configurable defaults. |
| **Bundle Run** | A concrete execution instance of a pinned Agent Bundle version with durable state, seats, Coordinator, workspace, and artifacts. |
| **Coordinator** | Per-run reasoning authority that remains dormant until a meaningful runtime event requires judgment. Guided by an Agent Bundle's natural-language escalation policy; cannot expand runtime permissions. Nested Bundle Runs have isolated Coordinators that bubble unresolved escalations up to the parent Coordinator. |
| **Daemon** | The authoritative local background process owning bundle execution, durable state, messaging, scheduling, PTYs, watchdogs, and crash recovery. |
| **Durable Mailbox** | Persistent message queue owned by a logical Seat supporting persist-before-delivery, acknowledgements, and retry deduplication. |
| **Durable Outbox** | Transactional pattern committing bundle state changes and outbound messages atomically so crashes cannot drop or duplicate transitions. |
| **Escalation Policy** | Natural-language policy declared on an Agent Bundle guiding when the Coordinator answers a question directly versus escalating up to the parent Coordinator or Orchestrator/user. Cannot grant extra runtime permissions. |
| **Evaluator** | Native Lattice Agent Bundle (schedulable by the user) that inspects local traces, transcripts, and outcomes to recommend, request approval for, or apply bounded versioned bundle improvements. Cannot expand its own authority. |
| **Execution Contract** | Step-level specification declaring inputs, outputs, handoff criteria, completion criteria, validation, transitions, retries/loops, and failure behavior. |
| **Execution Engine (Runtime)** | Deterministic, event-driven execution subsystem managing Bundle Run lifecycles, checkpoints, cycle counters, outbox commits, watchdogs, and automatic crash recovery. |
| **Harness** | An external coding/reasoning agent runtime (v1 targets: Codex, OpenCode; extensible to Claude Code and future harnesses) supplying reasoning inside a Seat via a Harness Adapter. |
| **Harness Adapter** | Harness-specific integration normalizing launch, input, explicit lifecycle hooks/events, transcript capture, native session IDs, resume, termination, and capability reporting over the local socket API. |
| **Local Socket API** | Shared local IPC interface (proposed: Unix domain sockets) connecting the TUI client, daemon runtime, and harness adapters using logical Seat addressing. |
| **Orchestrator** | Primary persistent user-facing conversational interface in a terminal pane. Discovers predefined Agent Bundles in the Bundle Registry, delegates runs, receives concise outcomes and escalations, and asks the user when necessary. |
| **Seat** | Stable logical identity owning an address, durable transcript, normalized context, and durable mailbox independently of the Agent Instance occupying it. Reopenable even after its process exits. |
| **Semantic Memory** | Optional, non-authoritative system-wide derived knowledge store (episodic events, semantic facts, procedural lessons) with background consolidation and provenance. Disabling it must not affect execution or recovery. |
| **Step** | A named node in an Agent Bundle's state machine (`agent`, `bundle`, or `parallel`), governed by an Execution Contract and declarative transitions. |
| **TUI Client** | Separate native terminal UI client (proposed: Ratatui) attaching to the Daemon over the local socket API to render panes, live Bundle Graph views (`AT-10`), status, artifacts, and pending approvals. Detaching does not interrupt work. |
| **Web Bridge** | Optional same-UID loopback process (`web/server.mjs`, also embedded in `lattice`) that attaches to the Daemon for a browser. It is not authoritative. A remote host is reached by Tailcat or an SSH local forward ([ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md)). |
| **Pane Address** | Machine-qualified pane target `m:w:t:p` (or `<query>@m`). `m` is a host's mesh name, a slug that is the same on every connected machine ([ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md)). |
| **Hub (mesh)** | The Web UI host that holds SSH/Tailcat connections to remotes and long-polls each one, so remotes can route requests through it to the hub and to each other ([ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md)). |
| **Watchdog** | Periodic computational check in the Execution Engine that detects stalled seats or crashed processes without routinely invoking LLM inference. |
| **Workspace** | Configured execution environment for a bundle/step specifying access mode (isolated Git worktree for code modification vs. shared read-only sources), artifact locations, and independent runtime permissions. |
