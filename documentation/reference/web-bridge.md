# Web Bridge Reference

**Status:** Draft v1 (Active)
**Governing ADR:** [ADR-0021](../decisions/0021-optional-web-bridge.md)

`lattice-web` is an optional process. `latticed` does not start it and does not listen on TCP.

## Bind

| Item | Value |
| --- | --- |
| Default listen | `127.0.0.1:7327` |
| Runtime directory | `$LATTICE_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/lattice`, else `/tmp/lattice-<uid>` |
| State directory | `$LATTICE_WEB_STATE`, else `~/.config/lattice-web` |
| Socket role | `tui`, using `control.token` from the runtime directory |

A non-loopback bind is rejected.

## Admission

| Request | Result |
| --- | --- |
| TCP peer is loopback, `Host` is loopback, no `X-Forwarded-For` | `drive` |
| Same, with `?watch=1` or `X-Lattice-Role: watch` | `watch` |
| `X-Forwarded-For` is set, or `Host` is not loopback | `drive` only when `Authorization: Bearer <LATTICE_WEB_TOKEN>` matches a configured token; otherwise `401` |
| A bearer token that does not match | `401`, including on loopback |

`watch` may call read methods. `seat.spawn_shell`, `bundle.start`, `bundle.cancel`, `escalation.respond`, and `approval.resolve` return `403`.

## HTTP

| Method and path | Body |
| --- | --- |
| `GET /api/health` | Bridge liveness. Does not require `latticed`. |
| `GET /api/bridge` | `system.ping` through `control.sock`. `503` when the daemon is down. |
| `POST /api/rpc` | `{ "method", "params" }` from the allowlist. The response is the daemon's JSON-RPC object. |
| `GET /api/machines` | Saved remotes plus `tunnel_open`. |
| `POST /api/machines` | `{ "label", "mode": "ssh"\|"direct", "ssh", "remote_port", "local_port" }`. `ssh` mode spawns `ssh -N -L 127.0.0.1:<local>:127.0.0.1:<remote_port> <ssh>`. |
| `DELETE /api/machines/<id>` | Forgets the remote and stops its SSH forward. |
| `/api/machines/<id>/<path>` | Proxies to that forward. Browser cookies, bearer tokens, and `X-Forwarded-*` are not sent onward. |
| `POST /api/attachments` | Uploads a pasted or selected image/file (up to 32 MiB, magic-byte validated for PNG/JPEG/GIF/WebP) into `<pane cwd>/.lattice/attachments/` (with auto-created `.gitignore`) and returns `{ id, path, url, name, mime, size }`. |
| `GET /api/attachments/<id>` | Serves a registered attachment preview by opaque 12-hex ID (`Cache-Control: private, no-store`). |

## WebSocket

`GET /ws?seat_id=<id>` attaches `pty.sock` in `screen_state` mode. Text frames:

| Direction | JSON |
| --- | --- |
| Server | `{ "type": "snapshot", "lines": ["..."] }` and `{ "type": "diff", "rows_changed": [{ "row", "text" }] }` |
| Client | `{ "type": "input", "data": "..." }` or `{ "type": "resize", "cols", "rows" }` |

`GET /ws/raw?seat_id=<id>&cols=<c>&rows=<r>` (also accepts `target=w1:t1:p1`) attaches `pty.sock` in `raw_pty` mode for interactive Terminal TUI rendering:

| Direction | JSON |
| --- | --- |
| Server | `{ "type": "init", "cols", "rows", "data": "<ANSI SGR snapshot>" }`, `{ "type": "data", "data": "<raw PTY bytes>" }`, `{ "type": "eof" }` |
| Client | `{ "type": "input", "data": "..." }`, `{ "type": "resize", "cols", "rows" }`, `{ "type": "scroll", "delta", "col", "row" }` |

`GET /api/machines/<id>/ws?seat_id=<id>` (and `/ws/raw`) opens a WebSocket to that machine and relays frames. A watch client does not receive a relay of `input`, `resize`, or `keys`.

## `w:t:p` Pane Targeting (`control.sock` & CLI)

Session pane RPCs (`session.pane.list`, `session.pane.get`, `session.pane.read`, `session.pane.send_text`, `session.pane.send_keys`, `session.pane.run`, `session.pane.resize`) accept Herdr-style `w:t:p` targets (`w1:t1:p1`, shorthand `1:1:1`, `workspace:tab:pane`, or direct `seat_id`).

## SSH forward

```text
ssh -N -o ExitOnForwardFailure=yes -o BatchMode=yes -o ServerAliveInterval=30 \
  -L 127.0.0.1:<local>:127.0.0.1:<remote_port> <user@host>
```

The target is one host token. A value that starts with `-` or contains a shell metacharacter is rejected. The remote `lattice-web` must already be listening.
