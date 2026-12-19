# 07. Deployment View

## 7.1 Local-First Native Topology (Primary)

Lattice executes natively on a single developer machine with **no mandatory containers, database servers, or hosted control planes** (`CON-01`). All remote integrations are explicitly opt-in (`SEC-04`).

```mermaid
flowchart TB
    subgraph Host["Local Developer Machine — Linux / macOS (Authoritative Node)"]
        subgraph UI["Interactive Terminal Session(s)"]
            TUI["Lattice TUI Client(s)<br/>(Attach / Detach Freely)"]
        end

        subgraph BG["Background Service"]
            Daemon["Lattice Daemon<br/>(Authoritative Execution Engine)"]
        end

        subgraph Harnesses["Managed Local Agent Processes (PTYs)"]
            H1["Codex Process<br/>+ Adapter (v1 #1)"]
            H2["OpenCode Process<br/>+ Adapter (v1 #2)"]
            H3["Future Harnesses<br/>(e.g., Claude Code — Deferred)"]
        end

        subgraph Storage["Local Persistence & Workspaces"]
            SQLite[("Local State DB<br/>(Proposed: SQLite)")]
            Artifacts["Per-Run Artifact Directory<br/>(Plans, Logs, Patches)"]
            Worktrees["Isolated Git Worktrees<br/>(1 per code-modifying agent)"]
            Shared["Shared Read-Only Repos / Logs"]
            Secrets["Separate Secret Store<br/>(Redacted from Exports)"]
        end

        LocalModel["Optional Local Model Server<br/>(LLM / Embedding / Reranker)"]
    end

    subgraph OptInRemote["Opt-In External Services (All Optional)"]
        RemoteLLM["Remote Model Endpoints<br/>(Inference / Memory Models)"]
        S3["Remote Backup Store<br/>(e.g., S3 — Single-Writer Async)"]
        OTLP["OTLP Telemetry Backend<br/>(e.g., Langfuse)"]
    end

    TUI <-->|"Local Socket<br/>(Proposed: Unix Domain Socket)"| Daemon
    Daemon <-->|"PTY + Local Socket"| H1
    Daemon <-->|"PTY + Local Socket"| H2
    Daemon <-->|"PTY + Local Socket"| H3
    Daemon <--> SQLite
    Daemon <--> Artifacts
    Daemon --> Worktrees
    Daemon --> Shared
    Daemon --> Secrets
    Daemon -.-> LocalModel
    Daemon -.->|"Opt-In"| RemoteLLM
    H1 -.->|"Opt-In"| RemoteLLM
    H2 -.->|"Opt-In"| RemoteLLM
    H3 -.->|"Opt-In"| RemoteLLM
    Daemon -.->|"Opt-In Async Encrypted Backup"| S3
    Daemon -.->|"Opt-In OTLP (Redacted)"| OTLP
```

---

## 7.2 Cross-Device Restore / Resume Topology (Optional Replication)

When optional remote replication is enabled (`ADR-0006`):

- **Single-writer model:** One local machine is the active authoritative writer at any time.
- **What is replicated:** Consistent state snapshots + incremental changes, referenced artifacts, and recovery metadata — encrypted, versioned, integrity-checked, and retried asynchronously.
- **Cross-device resume:** A second machine restores the latest consistent snapshot + artifacts locally and resumes execution from durable state.
- **Out of scope initially:** Simultaneous multi-device editing / active-active sync is explicitly deferred.

---

## 7.3 Deployment Constraints & Open Items

| Topic | Current Status | Reference |
| --- | --- | --- |
| **Operating system support matrix** | **Resolved ([ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md)):** Linux + macOS (Unix-first: native Unix domain sockets, PTYs, POSIX permissions). Windows deferred. | [ADR-0009](../decisions/0009-platform-v1-scope-and-adapter-priority.md) |
| **Socket path, permissions & auth** | **Resolved ([ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md)):** User-private `0700` dir + `0600` Unix sockets (`control.sock` JSON-RPC 2.0 NDJSON + `pty.sock` binary frames) + OS peer UID check (`SO_PEERCRED`/`getpeereid`) + role/seat-scoped tokens (`reference/socket-api.md`). | [ADR-0013](../decisions/0013-local-socket-protocol-and-auth.md) |
| **Sandboxing implementation** | **Resolved ([ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md)):** Container-free native OS sandboxing (Linux `bwrap`/Landlock, macOS Seatbelt) + harness passthrough, failing closed on `sandbox: strict`. | [ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md) |
| **Backup format & RPO/RTO targets** | Backup consistency format open (`OQ-09`); numerical RPO/RTO targets explicitly deferred. | `OQ-09` |
| **Secret storage mechanism** | **Resolved ([ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md)):** Typed references only (`env:`, `keychain:`, or separate `0600` secrets file); raw secrets rejected from config/DB and redacted before exports (`SEC-04`). | [ADR-0016](../decisions/0016-worktree-sandboxing-config-and-secrets.md) |
| **Browser and remote attach** | **Resolved ([ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md)):** Optional same-UID Web UI / host on loopback port 3478. Remotes use Tailcat or an SSH local forward. A container may reverse-proxy that port and does not receive the runtime directory. | [ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md) |

---

## 7.4 Optional Web Bridge

The Web UI is not part of the required local topology in §7.1. When it is started, it runs on the same machine and as the same user as the daemon:

```text
Browser -- HTTP / WebSocket --> web/server.mjs 127.0.0.1:3478
                                  |  control.sock + pty.sock (same UID, control.token)
                                  v
                                lattice daemon (process name latticed)

Browser on this PC -- HTTP / WebSocket --> Web UI here
                                             |  Tailcat or ssh -L 127.0.0.1:<local>:127.0.0.1:3478 user@other
                                             v
                                           lattice host / Web UI on the other PC --> lattice daemon there
```

nginx or another reverse proxy may publish the loopback port. It forwards the WebSocket upgrade and does not mount the runtime directory, `control.sock`, `pty.sock`, or `control.token`.
