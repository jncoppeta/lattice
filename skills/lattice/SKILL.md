---
name: lattice
description: "Control Lattice workspaces, panes, cross-agent comms, and per-agent 0ms live task DAGs (templates, rework, cloning) via `lattice` CLI."
---

# Lattice CLI (Zero-Filler Agent Manual)

Run `lattice` in shell (`--json` for JSON). Caller pane & workspace auto-detect via PID/CWD; peer queries auto-exclude self.

## Targeting (Comms + Per-Agent DAGs)
Accepts: partial label (`rev`), exact label (`Reviewer`), harness (`opencode|codex|claude|grok|agy`), `self`, `other`, `last`, tab, or `w:t:p`.
- `lattice agents [--all] --json` — live agents (`name`, `harness`, `target`, `state`, `cwd`)
- `lattice find <partial> --json` — fuzzy-search peers (custom labels rank first)
- `lattice whoami --json` — self pane, peers, last sender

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

## Rules
Build (`dag set`) or load (`dag use`) your DAG right away, record concise output on `pass`/`fail`, use `rework` to fix defects, use `batch` to minimize calls/tokens. Omit `--json` on routine DAG updates (default 1-line output uses ~15 tokens); use `--json` only when reading `use`/`ready` prompts or parsing JSON. Never restart `latticed`.
