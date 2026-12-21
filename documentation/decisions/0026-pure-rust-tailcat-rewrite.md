---
status: accepted
date: 2026-12-21
decision-makers:
  - Project Owner
  - Lattice Engineering
consulted: []
informed: []
---

# ADR-0026: 100% Pure-Rust Tailcat Rewrite (Zero Go/CGO/gVisor) & Pure-Rust Headless Host

## Context and Problem Statement

Previously, Lattice embedded two non-Rust runtimes inside the `lattice` CLI binary:
1. A ~38 MB Go/CGO static archive (`crates/lattice-tailcat/go-bridge/liblattice_tailcat.a`) pulling in `tailscale.com`, `wireguard-go`, and `gvisor.dev/gvisor` purely to obtain an unprivileged userspace WireGuard + DERP + IPv6/TCP stack.
2. A ~110 MB Bun-compiled copy of `web/server.mjs` embedded via `crates/lattice/build.rs` so CLI-only hosts could serve the remote HTTP/WebSocket API.

Both embedded runtimes inflated binary size (~150 MB), expanded the CVE and toolchain attack surface (Go stdlib + gVisor + Bun/JavaScriptCore), and complicated enterprise security reviews. The project owner decided to:
- Retain Tailcat's full wire compatibility (`tc...` addresses, public Tailscale/Tailcat DERP relays, and self-hosted private DERP relays),
- **Not** introduce a duplicate P2P transport (e.g., `iroh`) since a pure-Rust Tailcat rewrite already provides identical direct UDP + relay traversal without doubling attack surface,
- Replace the Bun headless host with a pure-Rust HTTP/1.1 + RFC 6455 WebSocket host (`crates/lattice-host`) linked directly into `lattice` (preserving the strict 2-component rule), and
- Isolate both agents and network-facing services using symmetric Linux + macOS native OS sandboxing (`crates/lattice-sandbox`) with zero root/admin privileges.

## Decision

1. **Pure-Rust Headless Host (`crates/lattice-host`, zero new third-party crates):**
   - Implements the headless Lattice Host HTTP/1.1 + RFC 6455 WebSocket API directly on `tokio` + `tokio-rustls` + `ring` (zero `axum`/`hyper`/`pin-utils` dependencies; 0 CVEs).
   - Serves `/api/health`, `/api/bridge`, `/api/auth/me`, `/api/rpc`, `/api/batch`, `/api/policy`, `/api/controller/*`, `/api/fs/*`, `/api/tls/decode-pairing-bundle`, `/api/tailcat/derp*`, `/api/mesh/*`, `/ws/presence`, `/ws/raw`, and `/ws`.
   - Enforces DNS rebinding protection, remote `?machine=` pivot rejection, per-boot `host.token` Bearer auth (opt-in strict localhost auth), Single Active Controller Lock (`409 CONTROLLER_OCCUPIED`), and full 17-toggle `MeshRbacPolicy`.
   - Replaces default Bun host embedding in `crates/lattice/build.rs` (`LATTICE_EMBED_HOST` is now opt-in only).

2. **100% Pure-Rust Tailcat Engine (`crates/lattice-tailcat`, zero Go/CGO/gVisor):**
   - **CBOR/Base64url Wire Codec (`cbor_wire.rs`):** Self-contained RFC 8949 CBOR + base64url no-pad codec wire-compatible with `tailcat`'s `tc...` addresses (`p`, `k`, `q`, `y`, `r`, `i`, `c`, `m`, `N`, `n`, `h`, `t`, `4`, `6`, `s`, `d`, `x`), `discoPrivateForNode`, `tcAddrForKey` (`fd7a:115c:a1e0::/48`), and `MeowPing`/`Meowed` packets.
   - **NaCl `crypto_box` (`nacl_box.rs`):** Self-contained DJB `X25519` + `HSalsa20` + `XSalsa20` + constant-time `Poly1305` (zero unmaintained `xsalsa20poly1305` crate) using `x25519-dalek = "3.0.0"` (`curve25519-dalek 5.1.0`, 0 CVEs).
   - **WireGuard `Noise_IKpsk2` (`wireguard.rs`):** Pure-Rust WireGuard handshake & transport (`Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`, mandatory non-zero 256-bit PQC PSK, TAI64N timestamps, BLAKE2s-128 MAC1, 2048-bit RFC 6479 sliding replay window) built on `x25519-dalek 3.0.0` + `blake2 0.10.6` + `ring::aead::CHACHA20_POLY1305` (0 CVEs).
   - **DERP v2 HTTPS Relay Client & Map Cache (`derp.rs`):** Pure-Rust `tokio-rustls` client implementing Tailscale DERP v2 (`GET /derp`, `Upgrade: DERP`, `DERP🔑` framing, NaCl `ClientInfo`/`ServerInfo`, `SendPacket`/`RecvPacket`/`KeepAlive`/`Ping`/`Pong`/`NotePreferred`), supporting **public DERP (`https://tailcat.dev/derpmap.json`)**, **self-hosted private DERP servers** (with optional custom CA PEM), **hybrid**, and **off** modes, plus full SSRF/DNS-pinning guards and on-disk ETag cache.
   - **Userspace IPv6/TCP Stack & Direct UDP Traversal (`netstack.rs`):** Powered by **`smoltcp = "0.14.0"`** (`medium-ip`, `proto-ipv6`, `socket-tcp`, `socket-udp`, 0 CVEs) replacing Go gVisor netstack — requires zero root/admin privileges and zero OS TUN devices. Includes RFC 5389 STUN endpoint discovery and Disco UDP direct-path probing with seamless DERP fallback.
   - **Peer Authorization & Single-Controller Gate:** Enforces `PeerRegistry` (`AllowClient`, 5m `--pair-once`, `max_active_controllers=1`, live revocation) directly inside the Rust WireGuard/DERP packet dispatcher.

3. **gVisor-Like OS Isolation Across Both Linux and macOS (`crates/lattice-sandbox`):**
   - `apply_network_service_sandbox()` applies symmetric zero-privilege confinement to pure-Rust Tailcat and headless host processes after startup:
     - **Linux:** `PR_SET_DUMPABLE=0` + `PR_SET_NO_NEW_PRIVS=1` + Landlock LSM (runtime dir RW + TLS/DNS RO only) + `seccomp-bpf` blocking `execve`, `execveat`, `setuid`/`setgid`, `ptrace`, `mount`, `bpf`, `io_uring_setup`, `userfaultfd`, `keyctl`, `kexec_load`, `TIOCSTI`, `TIOCLINUX`.
     - **macOS:** `PT_DENY_ATTACH` + `sandbox_init` Seatbelt profile with `(deny default)`, `(deny process-exec*)`, `(deny process-fork)`, `(deny process-info* (target others))`, `(deny mach-priv*)`, `(deny system-privilege)`, `(deny sysctl-write)`, and filesystem access restricted to `runtime_dir` + TLS/DNS trust stores.

## Consequences

- **Zero Go, Zero CGO, Zero gVisor, Zero Bun** needed to build or run `lattice`.
- **Single-language Rust binary** with ~10x smaller footprint and 0 Medium/High/Critical CVEs (`grype --fail-on medium`).
- **Known Operational Notes / Gaps Surfaced:**
  - Tailcat's experimental Go-only ML-KEM-768 hybrid WireGuard extension (`Hybrid: true`) is not yet standardized in RFC/WireGuard; Lattice provides post-quantum HNDL resistance on **both** layers via mandatory 256-bit `Noise_IKpsk2` PSKs on the outer Tailcat tunnel AND `X25519MLKEM768` TLS 1.3 mTLS on the inner channel. Addresses with `Hybrid: true` are parsed and flagged cleanly with an explicit diagnostic if dialed.
  - Direct UDP hole-punching uses standard STUN + Disco `Ping`/`Pong` with automatic fallback to public or self-hosted DERP relays when symmetric NATs block direct UDP.
