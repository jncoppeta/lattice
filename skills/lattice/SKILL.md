---
name: lattice
description: "REQUIRED whenever the user asks to make, create, build, load, update, reset, or follow a DAG, task DAG, or workflow for yourself (even without mentioning Lattice) — NEVER just print an ASCII/Mermaid DAG diagram; manage your real live per-pane DAG via `lattice dag` so it renders in the Lattice DAG UI. Also controls Lattice workspaces, panes, tabs, daemon transports (Tailcat default / opt-in SSH / --tui-only), file uploads, remotes (`lattice tailcat serve` / `lattice host start`), and cross-agent comms via the `lattice` CLI (which is also the daemon)."
---

# Lattice CLI (Zero-Filler Agent Manual)

Run `lattice` in shell (`--json` for JSON; `lattice <cmd> --help` for flags; `lattice --skill` prints this manual). Caller pane & workspace auto-detect via PID/CWD; peer queries auto-exclude self.

`lattice` is the single binary for the CLI, TUI, and daemon (`lattice daemon start|stop|status|version`). Typing bare `lattice` launches in **TUI-only mode** by default (auto-starting the daemon on local Unix sockets only — zero Tailcat, SSH, or network services). The Web UI (`web/`, port `3478`) is the browser client of that daemon.

## Daemon, Transports & Port Safety
Only **one** remote transport may be active at a time (default for `lattice daemon start`: **Tailcat**). Privileged port **22** (and ports `< 1024` without root) are **never** auto-started or bound.
- `lattice` (bare) — **TUI-only mode by default** (auto-starts daemon on local Unix sockets `control.sock` + `pty.sock` only; zero Tailcat, SSH, or network ports). Pass `--tui-only` / `--local-only` to also hide peers from any already-running host Web UI.
- `lattice daemon start [--port 3478] [--mtls] [--mtls-required]` — **default: Tailcat ON, SSH OFF** (unprivileged WireGuard/DERP plane; works with zero root access). Pre-set tunnel key with `--tailcat-seed <secret>`, `--tailcat-key-file <path>`, or `--tailcat-private-key` / `--tailcat-preshared-key` (or `LATTICE_TAILCAT_*` env vars) to skip random key generation. Pass `--mtls` for optional strict TLS 1.3 mTLS or `--mtls-required` to disable plain Unix sockets and fail closed.
- `lattice daemon start --ssh [--no-tailcat] [--port 3478]` — **SSH ON, Tailcat OFF** (unprivileged loopback host API on `127.0.0.1:<port>` for SSH port-forwarding; never binds port 22; `--tailcat --ssh` is rejected)
- `lattice daemon start --tui-only` (alias `--local-only`) — **local Unix sockets only** (`control.sock` + `pty.sock`); starts zero Tailcat, SSH, or TCP/UDP listeners
- `lattice daemon status|stop|version` — inspect active transport (`transport.mode`, `tailcat_active`, `ssh_active`, `port`, `tailcat_address`), stop, or print versions
- `lattice completions --install` (or `lattice completions bash|zsh|fish`) — install or print shell tab-autocomplete scripts (includes `daemon` subcommands & flags)
- `lattice doctor [--json]` — full health check (daemon, transport, Tailcat engine/key, installed harnesses, clipboard, git, optional modules)
- `lattice upgrade [--check] [--json] [--force] [--from-source] [--rollback]` — check for newer release / `origin/main` commit, or safely download/build, verify, atomically swap `~/.local/bin/lattice`, restart `lattice.service`, and auto-rollback on health-check failure (`system.update.status|check|install` RPCs)
- `lattice harness detect [--json]` / `lattice orchestrator harnesses` / `lattice orchestrator switch <codex|opencode|claude|agy|grok|cursor-agent|gemini|amp|aider|goose|mock>` — auto-detect installed harnesses and switch the Orchestrator Seat or worker profiles to ANY installed harness on the host

## Targeting (Comms + Per-Agent DAGs)
Accepts: partial label (`rev`), exact label (`Reviewer`), harness (`opencode|codex|claude|grok|agy`), `self`, `other`, `last`, tab, `w:t:p`, or an **immutable machine-qualified address**:
- `m<id>:w<id>:t<id>:p<id>` (e.g. `mv48v:w4:t9:p20` or `laptop:w1:t2:p1`) or `<label>@m` (e.g. `reviewer@laptop`). IDs are locked to each instance even when workspaces/tabs/panes move.
- Works from ANY connected host. Remotes reach hub agents and other peers through the hub relay; `last` / `lattice reply` route back across machines automatically.
- Unqualified targets resolve locally first; if none match locally, `ask`/`tell`/`read`/`wait` match a remote machine only when unambiguous.
- `lattice agents [--all] [--mesh] --json`: live agents (`name`, `harness`, `target`, `address`, `machine`, `state`, `cwd`)
- `lattice find <partial> --json` / `lattice whoami --json` / `lattice machines mesh --json`

## Workspaces, Tabs, Panes & Lifecycle
Every new pane auto-creates a blank DAG at `~/.local/share/lattice/dags/<seat_id>.dag.json` (auto-deleted when pane closes). Always pass `--cwd <dir> --wait-ready` when spawning agents. Closing the **last** pane, tab, or workspace on a host is allowed and automatically spawns a fresh blank pane, tab, or workspace in its place.
- `lattice workspace open <name> --program opencode --label <lbl> --cwd <dir> --wait-ready --json`
- `lattice spawn opencode --name <label> --cwd <dir> --wait-ready [--reuse] [--template <tpl>] --json`
- `lattice pane split <target> [--vertical|--horizontal]` / `lattice pane rename <target> <label>` / `lattice pane restart <target>`
- `lattice pane close <target>` / `lattice tab close <ws> <tab>` / `lattice workspace close <ws>`

## Cross-Agent Comms, Always-On MCP & File Uploads
Lattice embeds an **Always-On loopback Streamable-HTTP MCP server** (`/mcp`, `<1ms` discovery & event-driven wakeup, zero per-session spawn overhead) directly inside `lattice-daemon` (manifest: `<runtime_dir>/mcp.json`), alongside multi-lane durable messaging (`--lane`, priority preemption, fair round-robin draining, instant disconnect presence, and mutual-ask deadlock breaking):
- `lattice mcp install [--all] [--harnesses claude,codex,opencode,grok,cursor,agy] [--mode team|full] [--transport auto|http|stdio] [--dry-run]` — surgically add Lattice MCP to all installed coding harnesses
- `lattice mcp status [--json]` / `lattice mcp uninstall [--all] [--harnesses ...]` — inspect or cleanly remove Lattice MCP entries
- `lattice msg peers [--json]` / `lattice msg whoami [--name <role>]` — sub-ms workspace-scoped semantic peer discovery (auto-hides exited & unnamed shell decoys)
- `lattice msg send <target> "<msg>" [--lane <l>] [--priority N] [--no-reply-needed] [--machine <m>]` — multi-lane zero-PTY structured send
- `lattice msg inbox [--lane <l>] [--unread] [--auto-ack]` / `lattice msg wait [--timeout-ms 10000] [--min-messages N] [--lane <l>]` / `lattice msg reply [<id>] "<msg>" [--no-reply-needed]`
- `lattice ask <target> "<msg>" [--attach <file>...] [--timeout 180000] --json` — prompt peer, wait for clean reply (auto-breaks mutual A↔B ask deadlocks in `<1ms`)
- `lattice tell <target> "<msg>" [--attach <file>...] --json` — async push (peer answers via `lattice reply "<msg>"`)
- `lattice read <target> [--source auto|visible|all|transcript] [--lines 60] --json` — non-disruptive full scrollback read (zero viewport scrolling)
- `lattice upload <files...> [--dir <path> | --target <m:w:t:p> --attach] [--list-types]` — upload any WebUI-supported file (images, PDFs, audio/video, archives, docs, code, binaries up to 512 MiB) to local or remote machines
- `lattice download <remote_path> [-o <local>] [--machine <m>]`

## Per-Agent 0ms DAG (`lattice.dag/v1`)
File: `~/.local/share/lattice/dags/<seat_id>.dag.json` (`lattice dag path [-t <target>]`). Library: `~/.local/share/lattice/dag-templates/*.dag.json`.
Schema: `{schema:"lattice.dag/v1", seat_id, target, agent, template, title, nodes:[{id, title, deps:[], state:"pending|running|done|failed|skipped", prompt, criteria, result, attempt, rework_of}]}`.
Defaults to **your own pane's DAG**; pass `-t <your-label>` when multiple peers share the same CWD, or `-t <peer>` to control another agent's DAG.
- `lattice dag search <keywords> [--limit 10]` — fast ranked search across ALL saved DAG templates on this machine (returns top 10 matches, never floods context; alias: `find`; accepts `-t`)
- `lattice dag inspect <id>` — preview a saved template's steps, deps, and criteria before loading
- `lattice dag use <id-or-keywords> [--best] [--start] [-t <target>] --json` — load a saved DAG template (pass `--best` to auto-load the #1 search hit in one call; `--start` marks step 1 running immediately; returns `next` ready prompt & criteria)
- `lattice dag import <file-or-json> [--save <id>] [-t <target>]` — import a `.dag.json` file or inline JSON onto this pane (machine-scoped)
- `lattice dag set "<title>" "a:Step A,b:Step B>a,c:Verify>a+b" [-t <target>]` — build custom DAG (rejects cycles)
- `lattice dag clone <src> [-t <dst>]` — clone another agent's DAG tree (`--keep-state` preserves progress)
- `lattice dag start <node> [-t <target>]` — mark running
- `lattice dag pass <node> "<work/results>" [-t <target>] --json` — mark pass, record output, return unlocked `ready`/`next` (alias: `done`)
- `lattice dag fail <node> "<reason>" [-t <target>]` — mark fail
- `lattice dag rework <node> "<reason>" [--rerun <downstream|auto>] [-t <target>]` — adds linked `<node>#2` + `<downstream>#2` clones (preserving failure history; superseded nodes excluded from completion %)
- `lattice dag batch "pass:a=ok,start:b" [-t <target>]` — atomic in-order transitions (use JSON array `'[{"action":"pass","node":"a","result":"any, text=ok"}]'` when text contains commas/colons)
- `lattice dag reset [-t <target>] [--empty]` / `lattice dag add "d:Extra>c"` / `lattice dag status [-t <target>]` / `lattice dag list` / `lattice dag templates [query] [--limit 10]` / `lattice dag save-template <id>`

## Timed Goal Watches (`lattice watch`)
Idle-gated repeating or multi-step prompts for long-running agents (fires ONLY when target is `idle`/`done`, never interrupts `working`/`blocked`, auto-stops on pane close):
- `lattice watch panes [--search <q>]` — tree of workspaces/tabs/panes with targeting hints
- `lattice watch start <target> --goal "<goal>" --message "<msg>" --interval 3m [--ttl 24h] [--max-ticks 20] [--on-idle] [--until-dag-done] [--stop-on "<regex>"] [--step "P1" --step "P2"]`
- `lattice watch on|off|toggle <id>` / `lattice watch global on|off` / `lattice watch pause|resume|stop <id> [--reason "<evidence>"]`
- `lattice watch set <id> --message "..." [--goal "..."|--clear-goal] [--interval 5m]` / `lattice watch once <id>`
- `lattice watch status [<id>]` / `lattice watch jobs` / `lattice watch logs <id>` / `lattice watch history` / `lattice watch restart <id>`
- `lattice watch kill <id> --in 1h | --at <RFC3339>` — safe instance-bound one-shot stop
- **Self-service:** when a `[lattice-watch <id>] tick N` prompt arrives and the goal is verified complete, ALWAYS stop your own watch first: `lattice watch stop <id> --reason "<evidence>"`.

## Zero-Script Native Automation (Loops, Webhooks, Flows, Msg, Queues, Adapters)
Run end-to-end event pipelines directly in the pure-Rust daemon with zero bash/Python glue scripts (default worker identity auto-matches across `pull`/`ack`/`nack`/`heartbeat`):
- **Durable Queues (`lattice queue`)** — embedded Fjall queues with priorities, dynamic multi-lanes (`--lane <name>`, default `"default"`), delays, leases, backoff, DLQ, and cross-machine routing:
  - `lattice queue create <name> [--max-depth N] [--ttl-ms MS] [--dlq <dlq>] [--control-only]`
  - `lattice queue push <name> '<json>' [--lane <lane>] [--priority N] [--idempotency-key K] [--target-machine <m>]` (positional `'<json>'`, `--payload '<json>'`, `--payload-file <f>`, or piped stdin all work)
  - `lattice queue pull <name> [--lane a,b] [--strategy priority|round_robin|strict] [--limit 1] [--wait-ms N]`
  - `lattice queue ack <job_id> [--queue <name>] [--result '<json>']` · `lattice queue nack <job_id> [--error "..."] [--dead]` · `lattice queue heartbeat <job_id>`
  - `lattice queue list` · `lattice queue overview` · `lattice queue stats <name>` · `lattice queue pause|resume <name> [--lane <lane>]` · `lattice queue purge|delete <name>`
  - `lattice queue work [--queue q1 --queue q2] [--lane a --lane b] [--strategy round_robin|strict|priority] --to-agent <target> | --to-adapter <adapter> | --to-queue <dst> [--from-machine <m>]`
- **Native Loops (`lattice loop`)** — daemon-supervised `queue_consumer`, `adapter_poll`, `file_watch`, and `agent_watch` loops:
  - `lattice loop create <name> --kind <queue_consumer|adapter_poll|file_watch|agent_watch> [--queue <q>] [--lane <l>...] [--lane-strategy priority|round_robin|strict] [--target-queue <dst>] [--interval-ms N] [--disabled]`
  - `lattice loop list|get <name>|pause <name>|resume <name>|run <name>|logs <name>|delete <name>`
- **Inbound Webhooks (`lattice webhook`)** — verified HTTP ingest with HMAC-SHA256 / Bearer / Header auth, replay protection, JSON Schema validation, filter/transform/routes, and optional `--expose-via-hub`:
  - `lattice webhook create <name> [--auth hmac|bearer|header] [--expose-via-hub] ...`
  - `lattice webhook list|test|status|delete <name>`
- **Declarative YAML Flows (`lattice flow`)** — apply, inspect, or tear down multi-resource pipelines (queues, adapters, webhooks, loops) in one spec:
  - `lattice flow apply <file.yaml> [--dry-run]`
  - `lattice flow list|get <name>|delete <name> [--cascade]`
- **Durable Agent Messaging (`lattice msg`)** — idle-gated, durable local and cross-machine agent inbox/delivery:
  - `lattice msg send <target> "<body-or-json>" [--machine <m>]` / `lattice msg inbox` / `lattice msg ack <id>` / `lattice msg reply <id> "<msg>"` / `lattice msg list`
- **Outbound API Adapters (`lattice adapter`)** — REST / GraphQL / Protobuf with Vault auth, pagination, retry/backoff, safe redirects, `--proto-field tag=name`, filter/transform/routes, and `--target-machine`:
  - `lattice adapter create <name> --url <url> [--proto-field tag=name] [--target-machine <m>] ...`
  - `lattice adapter call <name> [--use-cursor]` / `lattice adapter cursor get|reset <name>`
- **Scoped Agent Self-Service Namespace:** agents authenticated with a seat token can self-create queues, loops, and flows inside `agent:<seat_slug>:*`, `seat.<seat_slug>.*`, or `run:<run_id>:*`, invoke adapters explicitly marked `allow_adapter_invoke`, and use `lattice msg` — without ever accessing Vault secrets or host-admin endpoints (`--control-only` queues and non-invocable adapters stay strictly denied).

## Optional Two-Layer mTLS Encryption (`lattice tls` & `lattice machines mtls`)
Add strict **TLS 1.3 mTLS** (local private CA, zero system roots, fail-closed verification, hybrid PQC `X25519MLKEM768`) on daemon IPC (`control`/`pty`), Hub/Web, and per-computer Tailcat/SSH channels (mTLS is the sole security-transport setting that may also be toggled, uploaded with certs, and tested from the local host Web UI):
- `lattice tls init` — generate local CA + `daemon`, `ui`, and `cli` certificates (`~/.config/lattice/tls`, `0o600`)
- `lattice tls issue <name> [--role client|server|peer]` / `lattice tls import --ca <p> --cert <p> --key <p>`
- `lattice tls enable [--required] [--strict-web]` — enable mTLS (`--required` disables plain Unix sockets and fails closed; `--strict-web` serves HTTPS mTLS on the main Web port)
- `lattice tls disable` / `lattice tls rotate` / `lattice tls status` (hybrid PQC `X25519MLKEM768` offered by default on mTLS & outbound adapters with classical fallback; set `LATTICE_PQC_REQUIRED=1` to require PQC-only)
- `lattice tls test [--machine <id> | --host 127.0.0.1 --port 3479 [--fallback-port 3478]] [--ca <p> --cert <p> --key <p>] [--server-name <san>] [--fingerprint <64hex>] [--dir <tls_dir>] [--pqc-required] [--json]` — run a live TLS 1.3 + hybrid PQC (`X25519MLKEM768`) mTLS handshake test (via Hub when `--machine` is given, or direct pure-Rust handshake otherwise; exits non-zero on failure and probes primary fallback health when optional)
- **Safe Primary-Transport Fallback:** when mTLS is optional (not `--mtls-required` / `LATTICE_MTLS_REQUIRED=1` / `mtls.json.required`), a failed mTLS handshake logs a stderr warning and safely falls back to the primary transport (`127.0.0.1:<web_port>` / Tailcat / SSH) without blocking communication; `--mtls-required` strictly fails closed and never falls back to plaintext.
- `lattice machines add <label> (--tailcat <tc…> | --ssh <user@host>) [--mtls] [--mtls-port <port>] [--mtls-ca <p> --mtls-cert <p> --mtls-key <p>] [--mtls-server-name <san>] [--mtls-fingerprint <64hex>]` — add a remote computer with optional mTLS & uploaded custom PEM bundle
- `lattice machines mtls <local|id> [--enable|--disable] [--port <port>] [--ca <p> --cert <p> --key <p> | --clear-certs] [--server-name <san>] [--fingerprint <64hex>] [--json]` — toggle mTLS, upload custom certs, or revert to host PKI for `local` or any remote machine
- `lattice machines test-mtls <local|id> [--port <port>] [--ca <p> --cert <p> --key <p>] [--server-name <san>] [--fingerprint <64hex>] [--json]` — run a live mTLS connection diagnostic via the local Hub (`POST /api/machines/<id>/test-mtls`; exits non-zero on failure)
- `lattice daemon start --mtls [--mtls-required]` (or env `LATTICE_MTLS=1`, `LATTICE_MTLS_REQUIRED=1`, `LATTICE_MTLS_STRICT_WEB=1`)

## Mesh RBAC & Policy Access (`lattice policy`)
Control which of the 16 Lattice features this node exposes (15 regular toggles default `ON`; **only `policy_remote_update` defaults `OFF`**; asymmetric per node). Policies are locally CLI-managed by default — enable `policy_remote_update` locally via CLI if you want to allow Web UI or remote policy toggles (`policy_read` controls whether Web UI and remote peers can inspect policies; `files_upload` and `files_download` enforce on **both** UI-to-machine and machine-to-machine transfers):
- `lattice policy list [--machine <peer> | --all-machines] [--json]` (aliases: `status`, `show`) — inspect all 16 boolean policy toggles (`policy_read`, `policy_remote_update`, `panes_view`, `panes_spawn`, `panes_input`, `files_read`, `files_write`, `files_upload`, `files_download`, `dags_templates`, `queues_expose`, `messaging_expose`, `loops_expose`, `adapters_expose`, `traces_evals_expose`, `memory_expose`)
- `lattice policy set <feature|all> <on|off> [--machine <peer>]` — toggle one feature (or `all`) ON/OFF (`all on` leaves `policy_remote_update` OFF unless explicitly enabled; `--machine <peer>` requires `policy_remote_update=on` on target)
- `lattice policy reset [--machine <peer>] [--json]` — reset policies to canonical defaults (`15 ON + policy_remote_update=OFF`)

## Tiered Hot/Cold Memory & Opt-In Hotwash (Pure-Rust Fjall LSM)
Lattice stores state & memory in an embedded pure-Rust **Fjall** LSM-tree (`fjall-lsm-pure-rust`, zero C/SQLite dependencies, native concurrent multi-writer + MVCC snapshots) with physically separate `memories_hot` and `memories_cold` partitions:
- **Hot → Cold → Roll-off:** memories start in `hot`; after **30 days** unused (`--memory-hot-days`), non-pinned memories demote to `cold` so they never bloat hot searches; after **60 days** unused in `cold` (`--memory-cold-days`), they roll off automatically during bounded maintenance & LSM compaction (`pinned` memories never demote or expire).
- **Miss-only cold fallback:** `lattice memory search "<q>"` searches `hot` first; it checks `cold` **only** on a full hot miss (promoting recalled hits back to `hot`). If cold also has nothing relevant — or if `--skip-cold` is passed — it returns `skipped_cold: true`.
- `lattice memory list [--tier hot|cold|all]` / `lattice memory search "<q>" [--tier hot|cold|all] [--skip-cold]` / `lattice memory add --title "..." --content "..." [--pin]` / `lattice memory maintain [--hot-days 30] [--cold-days 60]`
- **Opt-in Hotwash (never blocks startup):** disabled by default with no hardcoded harness/model. Configure when wanted: `lattice settings set --hotwash-enabled true --hotwash-harness <codex|opencode|claude|agy|grok|auto> [--hotwash-model <model|auto>]`

## Native Multi-Harness Tracing, 7-Day Roll-Off & OTLP Forwarding
Lattice includes a built-in pure-Rust trace collector (`local_traces` in Fjall) supporting **Claude Code, Codex, OpenCode, Antigravity (`agy`), Grok, and Cursor CLI** (alias: `lattice tracing`):
- **Smart auto-setup:** `lattice trace enable [--auto]` (configures ONLY installed harnesses, skips uninstalled cleanly) or `lattice trace enable --harness codex --harness opencode [--force]`; disable via `lattice trace disable --harness <h> | --all` (also exposed as `trace.enable` / `trace.disable` JSON-RPCs)
- **Hook shim + Local OTLP/HTTP receiver + Cost Pricing:** pairs `PreInvocation`→`PostInvocation` & `PreToolUse`→`PostToolUse` per `(seat_id, harness)` into one `trace_id` with real `latency_ms`, enriches AGY `transcript.jsonl` (`model`, `input_tokens`, `cache_read_tokens`, `output_tokens`, `prompt`, `output`), auto-computes 2025-2026 `cost_usd`, and auto-injects non-overriding `OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318` + `OTEL_RESOURCE_ATTRIBUTES=lattice.seat_id=<seat>` in PTYs
- **Aggressive 7-day max roll-off:** traces are capped at **<=7 days** and `50,000` spans max (auto-pruned on startup & hourly + Fjall compaction); prune on demand with `lattice trace prune [--days 7]`
- **Opt-in forwarding (Langfuse / Jaeger / custom OTLP):** `lattice trace forward --preset langfuse --header "Authorization=Basic <b64>"` or `lattice trace forward --preset jaeger --endpoint http://127.0.0.1:4318/v1/traces` (`--disable` to turn off; secrets redacted before forwarding)
- **Query & status:** `lattice trace list [--harness <h>] [--seat <id>] [--query <q>]` (matches both `pane-x3m` and `m:w:t:px3m` aliases) / `lattice trace status` / `lattice metrics`

## Remote Access (Default Port 3478)
- **Tailcat (default, unprivileged):** `lattice tailcat serve [--port N] [--seed <secret> | --key-file <path> | --private-key <key>]` — daemon + host API + Tailcat; prints `tc…` for Web UI → Add computer → Tailcat
- **Pre-provision deterministic/explicit Tailcat key (no random generation):** `lattice tailcat setkey --seed <secret>` or `--private-key privkey:<64hex> [--preshared-key psk:<64hex>]` or `--from-file <path>`
- **SSH (opt-in, loopback only):** `lattice host start|status|stop [--port N]` (or `lattice daemon start --ssh [--port N]`)
- **Start / Stop all local services:** `lattice up [--port N]` (alias `lattice start`) resumes an established systemd/launchd service if installed or starts a standalone service and prints its `tc…` tunnel token; `lattice stop [--force]` (alias `lattice down`) shuts down everything Lattice on this system. Use `lattice host stop` or `lattice daemon stop` to stop a single component.
- **Join from this host:** `lattice tailcat join <label> <tc…>` / `lattice machines add <label> --ssh user@host` (`--remote-port` if not 3478)
- `--web-port` / `LATTICE_WEB_PORT` if this computer's listen port changed.

## Rules
**NEVER just print an ASCII/Mermaid DAG diagram in chat when asked to make/build/follow a DAG for yourself** — always run `lattice dag set` (or `lattice dag use`) matching the exact stages requested (do not invent extra unnecessary nodes). Call `lattice dag start <id>` before doing each step (or `batch "pass:a=ok,start:b"`) so real elapsed durations are recorded and the Lattice DAG viewer updates live. Record concise output on `pass`/`fail`, use `rework` to fix defects, omit `--json` on routine DAG updates (~15 tokens; use `--json` only when reading `use`/`ready` prompts or parsing JSON). Leave the daemon running unless the user asks to restart it (`lattice daemon stop` / `start`).
