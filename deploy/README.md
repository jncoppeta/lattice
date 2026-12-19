# Host install (daemon + Web UI)

Lattice is two components: the `lattice` binary (CLI, TUI, and daemon) and the SvelteKit Web UI in `web/`.

```bash
scripts/install.sh                 # ~/.local/bin/lattice  (needs cargo, go, bun)
sudo scripts/install-host.sh       # systemd units + nginx vhost for this machine
```

Units:

| Unit | Command |
| --- | --- |
| `lattice.service` | `lattice daemon start` |
| `lattice-ui.service` | `node server.mjs` on `:3478` |

Remotes run `lattice tailcat serve` (or `lattice host start`).
