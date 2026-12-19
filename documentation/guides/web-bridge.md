# Run the Lattice web bridge

`lattice-web` is optional. `latticed` keeps running if you never start it.

## This computer

With `latticed` already up:

```bash
cargo run -p lattice-web -- serve
```

Open http://127.0.0.1:7327 . The page lists runs, opens a seat, starts a shell seat, and answers a pending escalation. Detach by closing the tab. The daemon keeps the seat.

To publish it the way this host publishes Ovis, point nginx at `127.0.0.1:7327`, forward `Upgrade` and `Connection`, and set `LATTICE_WEB_TOKEN`. Callers that arrive with `X-Forwarded-For` must send `Authorization: Bearer <token>`. Do not mount the Lattice runtime directory into a container.

## Another computer over Tailcat (only the Lattice CLI on that computer)

On the other computer (any network, including CGNAT such as Starlink):

```bash
lattice tailcat serve
```

It starts the daemon and the host API on `127.0.0.1:3478`, keeps a Tailcat tunnel up in the background, and prints a `tc…` address. In the Web UI, open **Add computer**, choose **Tailcat**, and paste the address. The port defaults to 3478. If you change it, run `lattice tailcat serve --port <port>` on the other computer.

If the UI says "Tailcat peer is online, but no Lattice host is listening", the tunnel is fine and `lattice tailcat serve` is not running there. "Offline or unreachable" means the peer itself is not up. See [ADR-0022](../decisions/0022-all-in-one-cli-host.md).

## Another computer over SSH

On that computer, start `lattice-web` on `127.0.0.1:7327` the same way. On this computer:

```bash
lattice-web machine add --label lab --ssh user@host
lattice-web serve
```

The page's Remote computers list opens an SSH local forward and then talks only to `127.0.0.1` on the far side. The far bridge sees a loopback client. This computer's browser token is not sent there.

`mode: direct` records a forward you already opened yourself (`ssh -L 127.0.0.1:<local>:127.0.0.1:7327 user@host`) and skips starting `ssh`.
