<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="web/static/brand/lockup-horizontal-dark.svg">
    <img src="web/static/brand/lockup-horizontal-light.svg" alt="Lattice" width="320">
  </picture>
</p>

<p align="center">
  Local-first seats for coding agents. One daemon owns the terminals.<br>
  The TUI and the web UI attach to the same sessions.
</p>

## TUI

![Lattice TUI, Settings tab with the orchestrator harness and theme](docs/images/tui.png)

`lattice` opens the detachable terminal. `Ctrl-b d` leaves it. The daemon keeps the seats.

## Web

![Lattice web UI with the sidebar, a shell, and the file explorer](docs/images/web.png)

The optional web client joins that same session from a browser: panes, files, paste, and the task graph.

## Capabilities

- Workspaces, tabs, and split panes
- Seats that stay up when the TUI or browser disconnects
- Harnesses in a pane, including Codex and OpenCode
- Agents that can find, ask, and answer each other
- Files, images, and folders dropped or pasted into a pane
- SSH and Tailcat links to other machines
- Watches, usage metrics, and a live task DAG

## Run

```bash
lattice
```

```bash
latticed stop
```

The engineering manual is in [`documentation/`](documentation/README.md). The web client lives in [`web/`](web/).
