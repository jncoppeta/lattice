---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decision on OQ-01, Spike A empirical report]
---

# ADR-0019: Pure-Rust v1 Terminal Emulation Stack Behind `TerminalEmulator` Trait

## Context and Problem Statement

The v0.1 baseline (`ADR-0008`, `OQ-01`, `RISK-01`) proposed `libghostty` + PTYs + Ratatui for terminal emulation and pane rendering, gated on prototype validation of FFI integration, color fidelity, resize, input latency, and build viability across Linux and macOS (`ADR-0009`).

**Spike A** ([`spike-a-terminal-validation.md`](../reference/spikes/spike-a-terminal-validation.md)) tested `libghostty-vt` crates alongside pure-Rust `alacritty_terminal 0.26.0` and `vt100 0.18.1` with `portable-pty 0.9.0` and `ratatui 0.30.2` on Linux (`rustc 1.94.1`, no Zig):

- Official `libghostty-vt` crates (`ghostty-vt 0.9.0+ghostty-vt.1.0.1`, `libghostty-vt 0.2.2`) require **Zig** on Linux (and `ghostty-vt 0.9.0` requires `rustc 1.96`).
- Community FFI crate `ghostty-vt-rs-sys 0.3.1` failed live `cargo build` attempting a `curl` download from a personal GitHub release inside `build.rs` and omits `x86_64-apple-darwin`.
- Pure-Rust **`alacritty_terminal 0.26.0` (Apache-2.0)** passed **14/14** fidelity checks (16/256/24-bit RGB truecolor, SGR attributes, wide CJK, combining graphemes, cursor tracking, alt-screen restore, **true line reflow on narrow resize**, and **native dirty-row tracking** for `pty.sock` `SCREEN_DIFF`), parsed 1 MiB of heavy ANSI at **45.6 MiB/s**, rendered 120×40 Ratatui split-pane frames (Bundle Graph + Seat PTY) at **mean 122 µs / p95 132 µs**, and passed 100% of `ADR-0018` license checks with zero Zig/C/FFI dependencies.
- Pure-Rust `vt100 0.18.1` failed line reflow (truncating 20 of 60 chars) and lacked native dirty-row tracking.

## Considered Options

1. **Adopt pure-Rust `alacritty_terminal` + `portable-pty` + `ratatui` behind an internal `TerminalEmulator` trait for v1, keeping `libghostty-vt` pluggable as an optional future backend**
2. **Require `libghostty-vt` for v1** (accepting Zig build dependency on Linux)
3. **Adopt `vt100` for v1** (rejecting line reflow and dirty-row tracking)

## Decision Outcome

Chosen option: **1. Pure-Rust `alacritty_terminal 0.26.0` + `portable-pty 0.9.0` + `ratatui 0.30.2` behind a `TerminalEmulator` trait for v1**, because it delivers full terminal fidelity, true reflow, native dirty-row diffing, sub-millisecond Ratatui split-pane rendering, zero Zig/C/FFI build friction across Linux and macOS (`x86_64` and `aarch64`), and 100% `ADR-0018` license compliance while preserving clean future opt-in support for `libghostty-vt`.

### Consequences

* **Good**, because `cargo build` works cleanly offline/vendored on Linux and macOS with zero Zig toolchain or `build.rs` network downloads (`CON-01`).
* **Good**, because `TermDamage::Partial` maps directly to `pty.sock` `SCREEN_DIFF` frames (`reference/socket-api.md`), and `ratatui 0.30.2` renders live Bundle Graph + Seat PTY panes ~126× faster than the 60 fps frame budget (`AT-10`).
* **Good**, because isolating emulation behind a `TerminalEmulator` trait allows adding `libghostty-vt` later behind a Cargo feature flag once official Linux prebuilts stabilize.
* **Bad / Trade-off**, because exotic Ghostty-specific protocols (e.g., Kitty graphics protocol) are deferred until needed.

### Invariants Enforced

* All daemon PTY emulation accesses go through the internal `TerminalEmulator` trait (no direct `alacritty_terminal` leakage into Execution Engine or socket wire types).
* Terminal emulation remains strictly observational (`CON-02`, `CON-09`); never a source of authoritative execution transitions.

## Links & Open Items

* Resolves: `OQ-01`, `RISK-01`
* Evidence: [`reference/spikes/spike-a-terminal-validation.md`](../reference/spikes/spike-a-terminal-validation.md), [`spikes/spike-a-terminal/`](../../spikes/spike-a-terminal/Cargo.toml)
* Updates: [ADR-0008](./0008-proposed-implementation-stack.md), [04. Solution Strategy](../architecture/04_solution_strategy.md), [05. Building Block View](../architecture/05_building_block_view.md), [11. Risks and Technical Debt](../architecture/11_risks_and_technical_debt.md)
