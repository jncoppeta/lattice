# Run the Lattice Web UI

The browser client is optional (`CON-01`). The daemon keeps running if you never start it.

Lattice ships as two components ([ADR-0022](../decisions/0022-all-in-one-cli-host.md)):

1. **`lattice`** — CLI, TUI, and daemon (`lattice daemon`).
2. **Web UI** (`web/`) — SvelteKit app plus the host API on loopback port **3478**.

## This computer

Install the binary, then start the UI from `web/`:

```bash
scripts/install.sh
cd web && npm ci && npm run build && npm start     # http://127.0.0.1:3478
```

`npm start` talks to `control.sock` / `pty.sock` as the same user as the daemon. If the daemon is not up, the UI starts it with `lattice daemon start`. On this host, systemd owns that (`lattice.service` + `lattice-ui.service`); see [`deploy/README.md`](../../deploy/README.md).

To publish it, point nginx at `127.0.0.1:3478`, forward `Upgrade` and `Connection`. Do not mount the Lattice runtime directory into a container.

## Another computer over Tailcat (only the Lattice CLI on that computer)

On the other computer (any network, including CGNAT such as Starlink):

```bash
lattice tailcat serve
```

It starts the daemon and the host API on `127.0.0.1:3478`, keeps a Tailcat tunnel up in the background, and prints a `tc…` address. In the Web UI, open **Add computer**, choose **Tailcat**, and paste the address. The port defaults to 3478. If you change it, run `lattice tailcat serve --port <port>` on the other computer.

If the UI says "Tailcat peer is online, but no Lattice host is listening", the tunnel is fine and `lattice tailcat serve` is not running there. "Offline or unreachable" means the peer itself is not up. See [ADR-0022](../decisions/0022-all-in-one-cli-host.md).

## Another computer over SSH

On that computer:

```bash
lattice host start          # daemon + host API on 127.0.0.1:3478
```

In the Web UI, open **Add computer**, choose **SSH**, and enter `user@host`. The UI opens `ssh -N -L 127.0.0.1:<local>:127.0.0.1:3478 user@host` and talks only to loopback on the far side.
