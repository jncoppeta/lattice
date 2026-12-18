---
name: lattice
description: "Control Lattice workspaces, tabs, agent panes, cross-agent comms, and 0ms live task DAG via `lattice` CLI."
---

# Lattice CLI (Zero-Filler Agent Manual)

Run `lattice` in shell. Add `--json` for structured output. Lattice auto-detects caller pane/workspace (even inside detached PTY daemons via CWD) and excludes self from peer queries.

## Discovery & Targeting
Targets accept: partial label (`core`), exact label (`Core-Builder`), harness (`opencode|codex|claude|grok|agy`), `other`, `last`, tab name, or `w:t:p`.
- `lattice agents [--all] --json` — live agents (`name`, `harness`, `target`, `state`, `cwd`)
- `lattice find <partial> --json` — fuzzy-search peers (custom labels rank first)
- `lattice whoami --json` — self pane, peers, last sender

## Spawn & Lifecycle
Always pass `--cwd <dir> --wait-ready` when spawning agents so tools/shell work immediately.
- `lattice workspace open <name> --program opencode --label <lbl> --cwd <dir> --wait-ready --json`
- `lattice agent open <harness> [--workspace <ws>] --name <label> --cwd <dir> --wait-ready --json` (shortcut: `lattice spawn`)
- `lattice pane rename <target> <label>` — set persistent searchable label
- `lattice pane close <target>` / `lattice workspace close <ws>` — close only panes/workspaces you created

## Cross-Agent Comms
- `lattice ask <target> "<msg>" [--timeout 180000] --json` — send prompt, wait for clean extracted reply
- `lattice tell <target> "<msg>" --json` — async push (recipient answers via `lattice reply "<msg>"`)
- `lattice reply "<msg>"` — instant <1ms reply to last sender
- `lattice read <target> --lines 60 --json` — read screen

## Built-In 0ms Task DAG (Token-Efficient)
Auto-selects active workspace DAG (no ID needed). Every update returns next `ready` nodes immediately and pushes live to WebUI in <1ms.
- `lattice dag new "<name>" --nodes "a:Step A,b:Step B>a@Worker,c>a+b"` — create DAG (`id:Title>dep1+dep2@Owner`; rejects cycles)
- `lattice dag add "d:Verify>c@QA"` — append nodes mid-flight
- `lattice dag start <node> [-o <owner>] [-m "<note>"]` — mark running
- `lattice dag done <node> [-m "<note>"]` — mark done, returns newly unlocked `ready`
- `lattice dag fail <node> [-m "<reason>"]` / `lattice dag skip <node>`
- `lattice dag batch "done:a=ok,start:b@Core,start:c@UI"` — atomic multi-node transition in 1 call
- `lattice dag status` / `lattice dag ready` / `lattice dag rm`

## Rules
Workers may spawn nested sub-agents and update DAG nodes directly. Use `dag batch` to save calls/tokens. Never restart `latticed`.
