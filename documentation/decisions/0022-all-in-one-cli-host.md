---
status: accepted
date: 2026-12-19
decision-makers: [Project Owner]
source: [ADR-0021, Tailcat remote attach debugging session 2026-12-19, CON-01, CON-02]
---

# ADR-0022: All-in-One CLI Host and Default Lattice Port 3478

## Context and Problem Statement

A Lattice Web UI reaches another computer by forwarding a local port, over Tailcat or SSH, to `127.0.0.1:<port>` on that computer. It then calls the Lattice host API there: `/api/bridge`, `/api/rpc`, `/api/fs/*`, `/api/attachments/*`, `/ws`, `/ws/raw`, `/ws/presence`. Only the Node host server (`web/server.mjs`) implements that API. It also owns `bus.sock`, which the CLI uses for workspaces, tabs, DAGs, watches, and agent messages.

A computer with only the `lattice` CLI installed therefore had nothing on that port. `lattice tailcat serve --standalone` started the tunnel, the remote UI's health probe got an empty reply, and the UI showed "Tailcat tunnel unreachable" even though the WireGuard/DERP path worked. The project owner wants a computer anywhere on the internet to be reachable by running only the Lattice CLI.

The default port was 7330. The project owner chose 3478 (STUN/TURN) as the single default port for both sides.

## Considered Options

1. **Embed the host runtime in the CLI.** `build.rs` compiles `web/server.mjs` into one executable with `bun build --compile` and embeds it in `lattice`. The daemon is bundled too (`lattice daemon start`).
2. **Port the host API to Rust** (about 57 routes plus three WebSockets, and the `bus.sock` features that live in Node).
3. **Require Node and a source checkout on every remote computer.**

## Decision Outcome

Chosen option: **1**, because it delivers the full host API with no runtime dependency today (no Node install, no checkout), reuses the code the UI already talks to, and leaves option 2 open as a later replacement behind the same port and API.

- `lattice tailcat serve` starts the daemon (if needed), starts the embedded host API on `127.0.0.1:<port>` (if nothing is answering there), asks the host to run Tailcat, and prints the `tc…` address. `--no-host` restores the tunnel-only behaviour. `--standalone` keeps the tunnel in the foreground.
- `lattice host start|stop|status` manages the host API without Tailcat (for example, for SSH remotes).
- Lattice ships as two components: the Web UI and the `lattice` binary, which is also the daemon. `lattice daemon <command>` replaces the `latticed` binary (the `latticed` crate is now library-only); the CLI/TUI always auto-start the daemon from their own binary; the daemon process is still named `latticed`. `scripts/install.sh` installs one file. The `lattice-web` crate is retired; the browser peer is `web/server.mjs`.
- The default Lattice port is **3478** everywhere: the Web UI listens on it, the CLI host API listens on it, and new remote connections forward to it.
  - Web UI: `PORT` env > saved setting (`<state>/web/network.json`, edited in the gear menu under **Network & ports**) > 3478.
  - CLI: `--port` on `host start` / `tailcat serve` (what this computer listens on), `--remote-port` / `LATTICE_REMOTE_PORT` on `machines add` / `tailcat join` (what a remote listens on), and global `--web-port` / `LATTICE_WEB_PORT` (where this computer's Web UI/host listens; pass it after changing the UI port).
- Tailcat's WireGuard/disco UDP socket prefers local port 3478 (`LATTICE_TAILCAT_UDP_PORT` overrides; `0` = random). The vendored `tailcat` module carries a one-field patch (`ListenPort`) for this. magicsock falls back to a random port when 3478 is taken.

### Consequences

* **Good**, because one command on a CLI-only computer makes it reachable from a Web UI anywhere, through CGNAT (for example Starlink), using only outbound connections.
* **Good**, because the UI now distinguishes "peer offline" from "peer online but no host" and names the command to run.
* **Bad / Trade-off**, because `lattice` grows by the size of the compiled host (about 110 MB) and building the embed needs Bun at build time. Without Bun, the build warns and the CLI looks for a `lattice-host` binary next to itself.
* **Neutral**, because the host API port is loopback-only on both ends, so changing it to 3478 does not by itself affect firewalls. The firewall-relevant part is the Tailcat UDP socket; when UDP is blocked, Tailcat still falls back to DERP over HTTPS (TCP 443).

### Invariants Enforced

* The host API binds loopback by default. Tailcat and SSH reach it locally on the host; the port is never exposed directly.
* `latticed` remains the only owner of PTYs and `control.sock`/`pty.sock` (`CON-02`). The embedded host is the same same-UID client the Node Web UI already was (`ADR-0021`).
* A host started by the CLI sets `LATTICE_HOST_CHILD=1`, so the `tailcat serve --standalone` it spawns never starts a second host.
* Nothing is required for `latticed` itself: the host and Tailcat remain optional (`CON-01`).

## Links & Open Items

* Supersedes nothing; extends [ADR-0021](./0021-optional-web-bridge.md) (the browser-facing host can now be launched by the CLI).
* CLI reference: [cli-and-tui.md](../reference/cli-and-tui.md#remote-access-all-in-one-host). Guide: [web-bridge guide](../guides/web-bridge.md).
* Open: replace the embedded Node host with a Rust implementation (option 2) once the API stabilises.
* Open: `latticed` session restore (`session.rs`) builds pane env from the default runtime dir, not the daemon's `--runtime-dir`.
* 2026-12-19: the `latticed` argv0/symlink path is gone. Use `lattice daemon`. Install scripts delete leftover `latticed`, `lattice-web`, and `lattice-pane` names.
