---
name: lattice
description: "REQUIRED whenever the user asks to make, create, build, load, update, reset, or follow a DAG, task DAG, or workflow for yourself (even without mentioning Lattice) — NEVER just print an ASCII/Mermaid DAG diagram; manage your real live per-pane DAG via `lattice dag` so it renders in the Lattice DAG UI. Also controls Lattice workspaces, panes, tabs, remotes (`lattice tailcat serve` / `lattice host start`), and cross-agent comms via the `lattice` CLI (which is also the daemon)."
---

# Lattice CLI (Zero-Filler Agent Manual)

Run `lattice` in shell (`--json` for JSON; `lattice <cmd> --help` for flags). Caller pane & workspace auto-detect via PID/CWD; peer queries auto-exclude self.

`lattice` is the CLI, TUI, and daemon (process name `latticed`). Bare `lattice` auto-starts the daemon and opens the TUI. The Web UI (`web/`, port 3478) is the browser client of that daemon. `lattice daemon start|stop|status|version`.

## Targeting (Comms + Per-Agent DAGs)
Accepts: partial label (`rev`), exact label (`Reviewer`), harness (`opencode|codex|claude|grok|agy`), `self`, `other`, `last`, tab, `w:t:p`, or a **machine-qualified address** for panes on other connected computers:
- `m:w:t:p` (e.g. `laptop:w1:t2:p1`) or `<label>@m` (e.g. `reviewer@devbox`). `m` is the machine's mesh name (shown by `lattice machines mesh`).
- Works from ANY connected host. A remote reaches the hub Web UI's agents (and other remotes) through the hub's relay. `last` / `lattice reply` route back across machines automatically.
- Unqualified targets resolve locally first. If nothing matches locally, `ask`/`tell`/`read`/`wait` use a match on another machine only when exactly one machine has it.
- `lattice agents [--all] [--mesh] --json`: live agents (`name`, `harness`, `target`, `address` = `m:w:t:p`, `machine`, `state`, `cwd`); `--mesh` includes every connected machine
- `lattice find <partial> --json`: fuzzy-search peers (custom labels rank first)
- `lattice whoami --json`: self pane (with `address`), machine identity, peers, last sender
- `lattice machines mesh --json`: this machine's identity + every reachable machine (`tunnel` direct / `relay` via hub)

## Spawn & Lifecycle
Every new pane auto-creates a blank DAG at `~/.local/share/lattice/dags/<seat_id>.dag.json` (auto-deleted when pane closes). Always pass `--cwd <dir> --wait-ready`.
- `lattice workspace open <name> --program opencode --label <lbl> --cwd <dir> --wait-ready --json`
- `lattice spawn opencode --name <label> --cwd <dir> --wait-ready [--reuse] [--template <tpl>] --json`
- `lattice pane rename <target> <label>` / `lattice pane close <target>` / `lattice workspace close <ws>`

## Cross-Agent Comms
- `lattice ask <target> "<msg>" [--timeout 180000] --json` — prompt peer, wait for clean reply
- `lattice tell <target> "<msg>" --json` — async push (peer answers via `lattice reply "<msg>"`)
- `lattice read <target> --lines 60 --json` — read screen

## Per-Agent 0ms DAG (`lattice.dag/v1`)
File: `~/.local/share/lattice/dags/<seat_id>.dag.json` (`lattice dag path [-t <target>]`).
Schema: `{schema:"lattice.dag/v1", seat_id, target, agent, template, title, nodes:[{id, title, deps:[], state:"pending|running|done|failed|skipped", prompt, criteria, result, attempt, rework_of}]}`.
Defaults to **your own pane's DAG**; pass `-t <your-label>` when multiple OpenCode peers share the same CWD, or `-t <peer>` to control another agent's DAG.
- `lattice dag set "<title>" "a:Step A,b:Step B>a,c:Verify>a+b" [-t <target>]` — build DAG (rejects cycles)
- `lattice dag use <template> [-t <target>] --json` — load premade tree (`code-review|feature-build|bug-triage|security-audit|release-verify`), returns `next` ready prompt & criteria
- `lattice dag clone <src> [-t <dst>]` — clone another agent's DAG tree (resets progress by default; `--keep-state` preserves it)
- `lattice dag start <node> [-t <target>]` — mark running
- `lattice dag pass <node> "<work/results>" [-t <target>] --json` — mark pass, record output, return unlocked `ready`/`next` (alias: `done`)
- `lattice dag fail <node> "<reason>" [-t <target>]` — mark fail
- `lattice dag rework <node> "<reason>" [--rerun <downstream|auto>] [-t <target>]` — adds linked `<node>#2` + `<downstream>#2` clones (keeping failure history; superseded nodes excluded from completion %)
- `lattice dag batch "pass:a=ok,start:b" [-t <target>]` — atomic in-order multi-node transitions (unlocks downstream deps mid-batch; string splits only before `<action>:`; use JSON array `'[{"action":"pass","node":"a","result":"any, text=ok"}]'` when result text contains commas/colons)
- `lattice dag reset [-t <target>] [--empty]` — reset DAG back to fresh state (default: strips rework clones & resets all steps to `pending`; `--empty` wipes to blank DAG)
- `lattice dag add "d:Extra>c"` / `lattice dag status [-t <target>]` / `lattice dag list` / `lattice dag templates`

## Timed Goal Watches / Loops (`lattice watch` / `lattice loop`)
Idle-gated repeating or multi-step prompts for long-running agents (fires ONLY when target is `idle`/`done`, never interrupts `working`/`blocked`, auto-stops on pane close):
- `lattice watch panes [--search <q>]` — tree of workspaces/tabs/panes with targeting hints
- `lattice watch start <target> --goal "<goal>" --message "<msg>" --interval 3m [--ttl 24h] [--max-ticks 20] [--on-idle] [--until-dag-done] [--stop-on "<regex>"] [--step "P1" --step "P2"]`
- `lattice watch on|off|toggle <id>` / `lattice watch global on|off` / `lattice watch pause|resume|stop <id> [--reason "<evidence>"]`
- `lattice watch set <id> --message "..." [--goal "..."|--clear-goal] [--interval 5m]` / `lattice watch once <id>`
- `lattice watch status [<id>]` / `lattice watch jobs` / `lattice watch logs <id>` / `lattice watch history` / `lattice watch restart <id>`
- `lattice watch kill <id> --in 1h | --at <RFC3339>` — safe instance-bound one-shot stop
- **Self-service:** when a `[lattice-watch <id>] tick N` prompt arrives and the goal is verified complete, ALWAYS stop your own watch first: `lattice watch stop <id> --reason "<evidence>"`.

## Remote access
Default port **3478**.
- Far side: `lattice tailcat serve [--port N]` — daemon + host API + Tailcat; prints `tc…` for Web UI → Add computer → Tailcat
- Far side (SSH): `lattice host start|status|stop [--port N]`
- This Web UI: `lattice tailcat join <label> <tc…>` / `lattice machines add <label> --ssh user@host` (`--remote-port` if the far side is not 3478)
- `--web-port` / `LATTICE_WEB_PORT` if this computer's listen port changed. Peer online but no host → `lattice tailcat serve` there.

## Rules
**NEVER just print an ASCII/Mermaid DAG diagram in chat when asked to make/build/follow a DAG for yourself** — always run `lattice dag set` (or `lattice dag use`) matching the exact stages requested (do not invent extra unnecessary nodes). Call `lattice dag start <id>` before doing each step (or `batch "pass:a=ok,start:b"`) so real elapsed durations are recorded and the Lattice DAG viewer updates live. Record concise output on `pass`/`fail`, use `rework` to fix defects, omit `--json` on routine DAG updates (~15 tokens; use `--json` only when reading `use`/`ready` prompts or parsing JSON). Leave the daemon running unless the user asks to restart it (`lattice daemon stop` / `start`).
