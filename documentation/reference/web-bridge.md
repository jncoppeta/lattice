# Web Bridge Reference

**Status:** Draft v1 (Active)
**Governing ADRs:** [ADR-0021](../decisions/0021-optional-web-bridge.md), [ADR-0022](../decisions/0022-all-in-one-cli-host.md)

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
| `POST /api/rpc` | `{ "method", "params" }` on the session/control bus. |
| `GET /api/machines` | Saved remotes plus tunnel state. |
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
