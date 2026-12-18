---
status: accepted
date: 2026-12-17
decision-makers: [Project Owner]
source: [Ovis host bridge and Herdr socket client, ADR-0001, ADR-0013, CON-01, CON-02, CON-03]
---

# ADR-0021: Optional Same-UID Web Bridge and SSH Remote Attach

## Context and Problem Statement

Lattice's accepted shape is a native daemon plus a detachable client (`ADR-0001`). Herdr and Ovis split that job across two products: Herdr owns panes and the Unix socket, and Ovis is a separate Bun process that dials the socket and serves HTTP and WebSocket on loopback. A browser never opens `herdr.sock`. On this host, nginx for `herdrui.omni-project.com` only reverse-proxies to `127.0.0.1:7317`. A remote PC is reached by an SSH local forward to a loopback bridge on that PC (`docs/remote-pcs.md` in the Ovis checkout).

Lattice needs the same control path: a browser on this machine, and a browser reaching another machine, must be able to list runs, answer escalations, and attach to a seat. `CON-01` forbids making a container or a hosted control plane required. `ADR-0013` closes any socket peer whose UID is not the daemon's. A container that dials `control.sock` fails that check or, if it is handed `control.token` to skip it, weakens the check.

## Considered Options

1. **One Lattice repo, two processes.** `latticed` stays authoritative. An optional `lattice-web` process, same UID, on loopback, is the only web peer of `control.sock` and `pty.sock`. A remote computer is an SSH local forward to that process. A container or nginx may reverse-proxy HTTP and must not receive the runtime directory.
2. **A second product repo**, the way Ovis is separate from Herdr.
3. **Put the web server inside `latticed`** and publish it in a container that bind-mounts the sockets.

## Decision Outcome

Chosen option: **1. One Lattice repo, two processes**, because Lattice already splits daemon and client inside one Cargo workspace, and Ovis is a second repo only because it is its own product. The web UI is optional in the same way remote backup is optional: `latticed` and `lattice` run with it absent (`CON-01`, `CON-10`).

### Consequences

* **Good**, because browsers can drive a live daemon and reach another computer without a hosted relay, and closing the browser does not stop a seat (`CON-03`).
* **Bad / Trade-off**, because a remote computer must already be running `lattice-web` on loopback before the SSH forward can attach. There is no account relay.

### Invariants Enforced

* `latticed` remains the only owner of PTYs, execution, and both sockets (`CON-02`).
* `lattice-web` runs as the same user as `latticed`, reads `control.token` itself, and sends `auth.hello` with role `tui`. Browsers never receive `control.token`, `control.sock`, or `pty.sock`.
* `lattice-web` binds a loopback address only. A direct loopback client may drive. A reverse proxy (`X-Forwarded-For` or a non-loopback `Host`) is admitted only when `LATTICE_WEB_TOKEN` is configured and presented. That token is not forwarded to a remote bridge.
* A remote Lattice is reached by `ssh -N -L 127.0.0.1:<local>:127.0.0.1:<remote lattice-web>`. The connection server proxies HTTP and WebSocket only as far as that forward.
* A container may reverse-proxy the loopback port. It is not required, and it does not receive the runtime directory.
* Watch clients may read. The bridge drops their input, resize, and drive RPCs. The socket still has roles `tui`, `cli`, and `adapter` (`ADR-0013`).
* Transcripts, graphs, escalations, and approvals come from `control.sock`, not from harness files on disk (`CON-09`).

## Links & Open Items

* Building block: [05 §5.2 A](../architecture/05_building_block_view.md). Deployment: [07 §7.4](../architecture/07_deployment_view.md).
* Wire reference: [web-bridge.md](../reference/web-bridge.md). How to run it: [web-bridge guide](../guides/web-bridge.md).
* The post-v1 A2A HTTP mapping in [socket-api.md §7](../reference/socket-api.md) is a different seam and does not authorize a browser or a container to dial `control.sock`.
