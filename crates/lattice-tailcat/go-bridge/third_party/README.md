# Vendored third-party Go modules

## `tailcat` (github.com/tailscale/tailcat v0.8.0, BSD-3-Clause)

Copied from the upstream v0.8.0 module (tests, `cmd/`, `swift/`, and release
tooling removed) with four Lattice patches:

1. `Server.ListenPort` / `Client.ListenPort` (uint16): preferred local UDP port
   passed to `wgengine.Config.ListenPort`. Upstream hard-codes `0` (random).
   Lattice defaults it to 3478, the STUN/TURN port that outbound firewalls
   rarely block, so direct WireGuard paths survive egress filtering more often.
   magicsock falls back to a random port when the preferred one is in use.
   See ADR-0022.
2. Eager home DERP connect & fast `MeowPing` backoff: `locoBackend.Start()`
   immediately opens the home DERP connection instead of waiting on a ~3 s IPv6
   STUN netcheck timeout, and `MeowPing` uses adaptive backoff
   (`75ms -> 150ms -> 250ms -> 500ms`) instead of a flat `1s` interval. This
   drops cold-start TTFB by ~95% (~4.0s to ~210ms).
3. Buffered `meowWait` + `Client.Rehandshake()`: replaces the one-shot
   `sync.OnceFunc` channel with a buffered channel so repeated re-handshakes
   work cleanly after remote restarts or network wakes. Combined with atomic
   `tailcat.Client` hot-swap + `SIGUSR1` recovery in `main.go`, full remote
   restart recovery drops from >12s timeout to ~234ms without dropping the local
   listener port.
4. `ProxyConns` 256 KiB `sync.Pool` buffers (`io.CopyBuffer`): replaces
   `io.Copy`'s default 32 KiB per-connection allocations for high-throughput
   file transfers and PTY streams.
5. Security hardening: `locoBackend` bounds the server peer table to 256
   entries with FIFO eviction + O(1) `clientsByIP` reverse lookup (preventing
   DERP `MeowPing` memory-exhaustion DoS and per-packet O(N) scans); client
   `onDERPRecv` authenticates `src == lb.serverPub` on `Meowed` ACKs; `main.go`
   enforces `ServedTCPPorts` defense-in-depth packet filtering on `serve` and
   rejects untrusted `tc...` addresses that set `InsecureForTests: true` or
   omit a WireGuard preshared key.
6. `Client.OnEndpointsChanged` + gVisor `TCPModerateReceiveBufferOption(true)`:
   triggers immediate direct-UDP `DiscoPing` upgrade the instant STUN/LAN
   endpoints arrive (instead of waiting for a 20s timer) and enables dynamic
   TCP receive-buffer moderation for high-BDP WAN/DERP links.
7. Non-destructive `forward` recovery in `main.go`: verifies live tunnel
   liveness via `cl.Ping` before replacing `curClient` (preventing single
   jittery dials or `SIGUSR1` wakes from tearing down active WebSockets), and
   drains replaced clients for 3s before closing.
8. No LAN/local-network discovery (`allowAdvertisedEndpoint` in `tailcat.go`):
   filters out `EndpointLocal`, RFC1918 private, link-local, CGNAT, multicast,
   and loopback addresses from `CallMeMaybe` advertisements so peers never probe
   private LAN subnets (prevents macOS Sequoia+ "Allow to find devices on local
   networks" prompts and eliminates wasted probes to Docker bridges).
9. `Server.ReconnectOnWake()` in `tailcat.go` + wall-clock sleep/wake &
   `SIGUSR1` watchdog in `main.go`: detects OS sleep/wake jumps (`>15s`) and
   explicit wake signals on `tailcat serve`, resets dead/half-open DERP TCP
   sockets via `SetNetworkUp(false/true)` + `Rebind()` + `ReSTUN("wake")`, and
   re-advertises endpoints so sleeping laptops/Macs recover reachability
   immediately instead of remaining silently deaf.

Drop this copy and the `replace` in `../go.mod` if upstream adds an equivalent
option.
