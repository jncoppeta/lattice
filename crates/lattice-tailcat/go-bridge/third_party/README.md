# Vendored third-party Go modules

## `tailcat` (github.com/tailscale/tailcat v0.8.0, BSD-3-Clause)

Copied from the upstream v0.8.0 module (tests, `cmd/`, `swift/`, and release
tooling removed) with one patch:

- `Server.ListenPort` / `Client.ListenPort` (uint16): preferred local UDP port
  passed to `wgengine.Config.ListenPort`. Upstream hard-codes `0` (random).
  Lattice defaults it to 3478, the STUN/TURN port that outbound firewalls
  rarely block, so direct WireGuard paths survive egress filtering more often.
  magicsock falls back to a random port when the preferred one is in use.
  See ADR-0022.

Drop this copy and the `replace` in `../go.mod` if upstream adds an equivalent
option.
