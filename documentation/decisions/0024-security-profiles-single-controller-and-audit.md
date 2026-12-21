---
status: accepted
date: 2026-12-21
decision-makers: [Project Owner]
source: [ADR-0013, ADR-0021, ADR-0022, Security Hardening Review 2026-12-21]
---

# ADR-0024: Security Permission Profiles, Single-Controller Exclusivity, Localhost Auth Hardening, mTLS Pairing, Private DERP, Signed Releases & Audit Logging

## Context and Problem Statement

Lattice's core architecture supports local-only TUI use (bare `lattice` auto-starts the daemon in `--tui-only` mode with zero network ports) as well as remote multi-machine control (`lattice up`, `lattice daemon start`, `lattice tailcat serve`, and SSH tunnels). A paranoid security audit identified seven high-impact exposure gaps when running Lattice on corporate or security-sensitive workstations:

1. **Loopback auto-admin gap:** `isDirectLoopbackRequest()` in `web/devices.mjs` automatically authenticated any unproxied `127.0.0.1` connection as full host admin without a secret, allowing unsandboxed same-UID processes or prompt-injected agents to call `http://127.0.0.1:3478/api/rpc`.
2. **Bearer `tc...` exposure & multi-peer access:** `tailcat.Server.AllowClient` was unset (`nil`), allowing any client that learned a `tc...` string to connect, and up to 256 concurrent peers could connect simultaneously.
3. **No scenario security profiles or panic switch:** Operators had to toggle 17 Mesh RBAC keys individually; there was no `work` profile or one-command `lattice lockdown`.
4. **No copy-paste mTLS pairing tool or one-time fallback notification:** mTLS fallback defaults to ON for resilience, but needed a clear one-time UI notice on connection establishment and test clicks, plus a zero-friction CLI/UI cert pairing tool.
5. **Hard-coded public DERP relays:** Tailcat always contacted `tailcat.dev/derpmap.json` with no CLI or Web UI option to enforce private corporate DERP servers or direct-only mode.
6. **Unsigned release artifacts:** `updater.rs` checked SHA-256 digests hosted alongside the binary on the same GitHub Release without cryptographic signature verification, and `system_remote_upgrade` defaulted ON even in strict environments.
7. **No tamper-evident local security audit log.**

## Decision Outcome

1. **Startup Ergonomics Preserved + Profile Overrides:**
   - Bare `lattice` remains strictly `--tui-only` (local IPC only, zero network ports).
   - `lattice up` and `lattice daemon start` retain the full-access (`full`) default + public Tailcat convenience behavior unless `--profile <name>` (`LATTICE_PROFILE`) or explicit transport flags are supplied.
2. **Single-Controller Exclusivity & Default 1-Peer Pairing (`--pair-once`, `--pair-window 5m`):**
   - On `lattice up` / `lattice daemon start`, remote pairing defaults to **1 authorized peer (`--pair-once`) with a 5-minute pairing window (`--pair-window 5m`)**. Once paired (or once the 5-minute timer expires), the pairing window closes automatically and rejects all other peers.
   - Even when `--allow-multi-pair` is explicitly enabled to authorize multiple trusted UIs (e.g., laptop + desktop), Lattice enforces a **Single Active Controller Lock (`--max-remote-controllers 1`)** across both Tailcat (`Server.AllowClient` + active peer slot) and Host/SSH RPC leases (`409 CONTROLLER_OCCUPIED` / `ERR_CONTROLLER_LOCKED`, `MAX_UPSTREAMS=1`). Remote lease takeover is disabled by default (`--allow-controller-takeover` opt-in only).
3. **Named Scenario Permission Profiles & `lattice lockdown`:**
   - Built-in local-CLI-only profiles: `full` (default for `lattice up`), `homelab`, `pair-coding`, `observer`, `ci-runner`, `work`, and `lockdown`, plus user-saved `custom:<name>` profiles.
   - `system_remote_upgrade` is **OFF in all secure profiles** (`work`, `lockdown`, `observer`, `pair-coding`, `ci-runner`) and ON only in `full`/`homelab`.
   - `lattice lockdown [--revoke-peers] [--rotate-keys] [--kill-agents] [--clear-tokens]` atomically disables all 17 Mesh RBAC toggles, severs all active remote tunnels and WebSockets, evicts controller leases, disables Tailcat auto-restore, and logs a `CRITICAL` audit event.
4. **Loopback `127.0.0.1:3478` Auth Hardening & Process Protection:**
   - Mint a per-boot 256-bit `host.token` (`0600`) and single-use browser bootstrap nonce; remove implicit TCP loopback auto-admin unless explicit `--allow-unauthenticated-localhost` is passed (forbidden in `work`/`lockdown`).
   - Apply `PR_SET_DUMPABLE=0` (Linux) / `PT_DENY_ATTACH` (macOS release) on daemon/Tailcat processes to block same-UID `ptrace` / memory scraping.
5. **Pure-Rust mTLS Pairing Tool & One-Time Fallback Notice:**
   - Extend `lattice tls` (built on zero-CVE `crates/lattice-ipc/src/x509.rs`) with `lattice tls guide` and `lattice tls pair host|ui|sign` producing optional passphrase-encrypted copy-paste bundles (`ltmtls1:...`) and zero-private-key-transfer CSRs (`ltcsr1:...`).
   - Keep mTLS fallback defaulting to ON (unless `--mtls-required` / `work` / `lockdown` / per-machine Strict mTLS), emitting a **single one-time UI system notification** when a connection establishes in fallback mode and whenever the user clicks **Test mTLS connection**.
6. **Public / Private / Direct-Only DERP Controls (CLI + Web UI):**
   - Support `--derp-mode public|private|hybrid|off`, named saved private DERP servers (`lattice tailcat derp add|list|use|remove|test`), optional TLS cert SHA-256 pinning, and strict local-only RFC1918 exemptions (never permitting loopback or cloud IMDS SSRF).
   - Expose matching Relay Mode toggle and Private DERP selector/manager in the Web UI under Tailcat settings.
7. **Ed25519 Signed Releases & Hash-Chained Security Audit Log:**
   - Sign release manifests with Ed25519 (`ring::signature::ED25519`, zero new crypto crates) verified against compiled-in trusted release public keys with anti-rollback SemVer checks.
   - Record security-relevant actions in an append-only, secret-redacted, SHA-256 hash-chained `~/.local/state/lattice/audit.jsonl` (`0600`) verifiable via `lattice audit verify`.

### Consequences

* **Good:** Eliminates bearer-key exposure, concurrent multi-controller hijacking, implicit localhost RCE, public-DERP DLP violations, and unsigned binary updates while keeping `lattice` (TUI-only) and `lattice up` ergonomics intact.
* **Neutral:** Existing users who want multiple paired UIs on one host pass `--allow-multi-pair` (still protected by 1-active-controller exclusivity).
* **Trade-off:** Legacy clients without a persistent Tailcat identity key require either upgrading or explicit `--allow-unpinned-bearer` (disallowed in secure profiles).
