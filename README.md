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

## Components

Lattice has two parts:

| Part | What it is |
| --- | --- |
| **`lattice`** | One executable: the CLI, the TUI, **and the daemon** (`lattice daemon`). It also carries the Tailcat engine and the host API that remote Web UIs connect to. |
| **Web UI** ([`web/`](web/)) | The browser client. It talks to the local `lattice` daemon and connects to other computers over Tailcat or SSH. |

## Install

```bash
scripts/install.sh              # builds and installs ~/.local/bin/lattice (needs cargo, go, and bun)
sudo scripts/install-host.sh    # this machine: systemd daemon + Web UI on 3478
```

Web UI:

```bash
cd web && npm ci && npm run build && npm start     # http://127.0.0.1:3478
```

## Run

```bash
lattice
```

`lattice` starts the daemon for you. To manage it directly:

```bash
lattice daemon status
lattice daemon stop
```

## Reach a computer from anywhere

On the computer you want to reach, only `lattice` is needed:

```bash
lattice tailcat serve     # starts the daemon, host API, and Tailcat; prints a tc… address
```

In the Web UI, open **Add computer**, choose **Tailcat**, and paste the address. It works through NAT and CGNAT (for example Starlink) using only outbound connections.

## Ports

Both sides use **3478** by default.

| What | Default | Change it |
| --- | --- | --- |
| Web UI / host API listening port | 3478 | Web UI: gear menu → **Network & ports**. CLI: `lattice tailcat serve --port N` or `lattice host start --port N`. After changing the Web UI's port, pass `--web-port N` (or `LATTICE_WEB_PORT`) to the CLI on that computer. |
| Port of a remote computer | 3478 | Web UI: **Add computer** (per connection) or **Network & ports** (default). CLI: `--remote-port N`. |
| Tailcat UDP | 3478 (random if busy) | `LATTICE_TAILCAT_UDP_PORT` (`0` = random) |

Run `lattice --help`, `lattice tailcat serve --help`, or `lattice host --help` for every flag. `lattice --skill` prints the agent manual.

The engineering manual is in [`documentation/`](documentation/README.md). The web client lives in [`web/`](web/).
