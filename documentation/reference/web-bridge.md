# Web Bridge Reference

**Status:** Draft v1 (Active)
**Governing ADRs:** [ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md), [ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md) (proposed)

The browser peer is `web/server.mjs` (SvelteKit Web UI locally; a headless copy is embedded in the `lattice` binary for CLI-only computers). The daemon does not listen on TCP. The `lattice-web` crate is retired.

## Bind

| Item | Value |
| --- | --- |
| Default listen | `127.0.0.1:3478` |
| Runtime directory | `$LATTICE_RUNTIME_DIR`, else a live `control.sock` under `$XDG_STATE_HOME/lattice/run` or `~/.local/state/lattice/run` |
| State directory | `$LATTICE_STATE_DIR`, else `~/.local/state/lattice` |
| Socket role | `tui` / `cli`, using `control.token` from the runtime directory |

The host API binds loopback by default. Tailcat and SSH reach it locally on the host.

## HTTP (selected)

| Method and path | Body |
| --- | --- |
| `GET /api/health` | Host liveness. Does not require the daemon. |
| `GET /api/bridge` | `system.ping` through `control.sock`. Used by `lattice host status` and remote probes. |
| `GET /api/system/metrics` | Host CPU %, Memory %, Disk %, uptime, and load averages for the footer status bar (also proxied per remote machine via `/m/<id>/api/system/metrics`). |
| `GET / PUT /api/preferences` | Persisted Web UI settings (`<state>/web/preferences.json`), synced with the Settings modal across browsers. |
| `GET / PUT /api/alerts/webhook`, `POST /api/alerts/webhook/test` | Outbound alert webhook configuration and test delivery. |
| `POST /api/rpc` | `{ "method", "params" }` on the session/control bus. |
| `GET /api/machines` | Saved remotes plus tunnel state. Entries carry the mesh `name` / `machine_id`. |
| `GET /api/mesh` | This host's identity, every machine reachable for `m:w:t:p` routing (`self` / `tunnel` / `relay`), and the upstream hubs that poll it. |
| `POST /api/mesh/poll` | Hub → remote long poll (loopback only). Body `{ hub, peers, timeout_ms }`; reply `{ self, requests: [{ id, to, method, params }] }`. |
| `POST /api/mesh/result` | Hub → remote result for a relayed request (loopback only). Body `{ id, result }` or `{ id, error }`. |
| `/ws`, `/ws/raw`, `/ws/presence` | Seat PTY and presence WebSockets. |

## Remote access

| Command | What it does |
| --- | --- |
| `lattice tailcat serve` | Daemon + host API on 3478 + Tailcat tunnel; prints a `tc…` address. |
| `lattice host start` | Daemon + host API on 3478 (for SSH remotes). |
| `lattice daemon start` | Daemon only (`control.sock` / `pty.sock`). |

A remote Lattice over SSH is:

```text
ssh -N -o ExitOnForwardFailure=yes -o BatchMode=yes -o ServerAliveInterval=10 \
  -L 127.0.0.1:<local>:127.0.0.1:3478 <user@host>
```

The far side must already be running `lattice host start` or `lattice tailcat serve` (or the full Web UI) on that port.

## Machine mesh (`m:w:t:p`)

See [ADR-0023](../decisions/0023-machine-qualified-pane-addresses.md).

| Target | Resolved on |
| --- | --- |
| `laptop:w1:t2:p3` | machine `laptop`, pane `w1:t2:p3` |
| `reviewer@laptop` | machine `laptop`, best match for `reviewer` |
| `laptop:reviewer` | machine `laptop`, unless the whole string already resolves locally |
| `w1:t2:p3`, `reviewer` | the handling machine; if nothing matches there, `ask`/`tell`/`read`/`wait` use a match on another machine only when exactly one machine has it |

- Identity: `<state>/web/local-machine.json` stores `machine_id` (UUID) and `label`. The address name is the slug of the custom label, otherwise the slug of the hostname. `LATTICE_MACHINE_NAME` overrides it.
- Routes: `self`; `tunnel` (this host's SSH/Tailcat forward, `/api/rpc`); `relay` (queued for an upstream hub, which polls `/api/mesh/poll` and routes the request to itself or to one of its tunnels). `_hops` is at most 4.
- Cross-machine requests remove `_caller_*` and carry `_from { machine_id, machine, seat_id, target, address, name, harness }`. The receiving `tell` tags the message with the sender's `m:w:t:p`, so the recipient can answer with `lattice reply`.
- Deadlines: `ask` / `wait` / `run` / `open` get `timeout_ms + 15 s`; everything else gets at least 15 s.
- `LATTICE_MESH=0` disables routing and the relay. `LATTICE_MESH_DEBUG=1` logs poll failures.
