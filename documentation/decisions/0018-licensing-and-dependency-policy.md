---
status: accepted
date: 2026-12-10
decision-makers: [Project Owner]
source: [User decision on OQ-14, design_decisions.pdf §Deferred]
---

# ADR-0018: Dual MIT / Apache-2.0 Project License and Permissive Dependency Policy

## Context and Problem Statement

Before pulling third-party crates, FFI libraries (such as `libghostty`), or runtime dependencies into Stage 1–2 validation spikes (`ADR-0008`), Lattice needs an explicit project license and dependency license policy (`OQ-14`, `CONV-03`).

## Considered Options

1. **Dual `MIT OR Apache-2.0` project license + permissive dependency allowlist (no GPL/AGPL copyleft)**
2. **`Apache-2.0` only**
3. **`MIT` only**
4. **Proprietary / All Rights Reserved**

## Decision Outcome

Chosen option: **1. Dual `MIT OR Apache-2.0` project license with a permissive third-party dependency allowlist**, matching standard Rust ecosystem conventions and keeping reuse boundaries clean across MIT-licensed and Apache-2.0-licensed libraries.

### Dependency License Policy

- **Allowed without exception:** `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `BSL-1.0`, `CC0-1.0`, `Unlicense`.
- **Requires explicit project-owner approval:** Weak copyleft (`MPL-2.0`, `LGPL-*`).
- **Disallowed:** Strong copyleft (`GPL-*`, `AGPL-*`) and unlicensed/proprietary transitive dependencies.
- **Verification:** Audit dependency licenses automatically during Stage 1 scaffolding (e.g., `cargo-deny` if Rust is confirmed in `ADR-0008`).

### Consequences

* **Good**, because every spike can immediately vet crates and C/Zig libraries (such as `libghostty` or SQLite bindings) against clear, objective license gates.
* **Good**, because dual `MIT OR Apache-2.0` maximizes compatibility with the broader Rust and systems tooling ecosystem.
* **Bad / Trade-off**, because any strong-copyleft library candidate must be excluded or isolated strictly as an external user-installed binary rather than linked.

### Invariants Enforced

* No `GPL-*` or `AGPL-*` dependency may be linked into Lattice binaries.
* Every third-party dependency introduced during spikes or implementation must have its license verified against the allowlist above.

## Links & Open Items

* Resolves: `OQ-14`
* Updates: [02. Architecture Constraints](../architecture/02_constraints.md) (`CONV-03`), [11. Risks and Technical Debt](../architecture/11_risks_and_technical_debt.md) (`RISK-05`, `OQ-14`)
* Related: [ADR-0008](./0008-proposed-implementation-stack.md)
