---
status: proposed
date: 2026-12-19
decision-makers: [Project Owner]
source: [ADR-0021, ADR-0022, multi-machine targeting review 2026-12-19]
---

# ADR-0023: Machine-Qualified Pane Addresses (`m:w:t:p`) and Hub Relay

## Context and Problem Statement

A Web UI can connect to several computers (SSH or Tailcat forwards, ADR-0021/0022). Before this decision, pane targets were `w:t:p` and only meant something on the machine resolving them. Cross-machine work had these gaps:

1. Only one direction worked. The Web UI host (the **hub**) could forward a request to a remote with `--machine <id>`. A remote had no route back, so an agent on the remote could not message, ask, or schedule work on the hub's agents. Two remotes could not reach each other.
2. Machine references were relative to the hub. Tunnel ids (`s1`, `tc1`) exist only in the hub's `tunnels.json`. Every host defaulted to the label "This computer", so there was no name that worked on every machine.
3. Forwarding had bugs. `forwardToMachine` used a fixed 15 s timeout, so a cross-machine `ask` (default 120 s) always failed. It also forwarded the hub's `_caller_pid` / `_caller_cwd` / `_caller_seat_id`, which the remote then matched against its own processes. That could attribute the message to the wrong local pane.
4. Replies (`lattice reply`, `last`) only knew local seat ids.

## Considered Options

1. **Machine-qualified addresses, with the hub relaying requests it receives over a long poll that it opens itself.**
2. **Reverse SSH forwards (`ssh -R`) / a second Tailcat tunnel from each remote back to the hub.** Each remote would then need credentials for the hub and a tunnel lifecycle of its own.
3. **A WebSocket relay link.** It works like option 1 but needs WebSocket client and server framing in the host, which currently has no `ws` dependency.

## Decision Outcome

Chosen option: **1**. The hub already holds an authenticated loopback path to every remote. It uses that path to open a long poll, and the remote hands back requests through the poll. No new credentials, ports, or dependencies are needed. Latency stays low: a queued request completes the waiting poll at once.

### Identity

Every host has `{ machine_id, name, label, hostname }`:
- `machine_id`: a UUID, persisted in `<state>/web/local-machine.json`.
- `name`: the `m` in addresses. It is the slug of the custom label, otherwise the slug of the hostname. `LATTICE_MACHINE_NAME` overrides it. It never contains `:`, `@`, or spaces.

The hub learns each remote's identity on the first poll and stores it in the tunnel entry as `mesh_identity`.

### Address grammar

| Form | Meaning |
| --- | --- |
| `m:w:t:p` (4 segments) | Always machine-qualified. |
| `<query>@m` | Any local target form (label, harness, `w:t:p`, seat id) resolved on machine `m`. |
| `m:<query>` (2–3 segments) | Machine-qualified only if `m` names a known machine **and** the whole string does not already resolve locally. Existing `w1:p4`, `w1:t2`, and `1:2` forms are never reinterpreted. |
| `w:t:p` / `<query>` | Unqualified. Resolved on the machine that handles the request. If nothing matches locally, `ask`/`tell`/`read`/`wait` try the other machines and use the match only if exactly one machine has it. |

A machine reference matches: `local`/`self`; this host's name, label, hostname, or `machine_id`; a tunnel's id, label, or learned identity; or a relay peer's name or `machine_id`. A tunnel that loops back to this host counts as `self`.

### Routing

- **self**: handled locally.
- **tunnel**: `POST /api/rpc` over the SSH/Tailcat forward. The deadline comes from the method: `ask`/`wait`/`run`/`open` get `timeout_ms + 15 s`, and nothing gets less than 15 s.
- **relay**: the hub polls each connected remote with `POST /api/mesh/poll`. The poll body carries `{ hub, peers }`. `peers` is the hub plus every machine the hub can reach, which is how a remote learns names like `hub` and `other-remote`. The remote returns any requests it has queued. The hub routes each request to itself or to one of its tunnels, and posts the result to `/api/mesh/result`. `_hops` is capped at 4.
- `/api/mesh/poll` and `/api/mesh/result` accept only direct loopback requests with no proxy headers (`auth.via === 'local'`), which is how a hub's forward arrives. Paired browser devices are refused.

### Sender identity and replies

- Before a request leaves a host, the `_caller_*` hints are removed. A `_from` object `{ machine_id, machine, seat_id, target, address, name, harness }` is attached instead.
- The receiving `tell` tags the message `[from <name> (<harness> <m:w:t:p>) — reply via: lattice reply "<msg>"]` and records the remote sender as that pane's last sender.
- Reply waiters are keyed by local seat id, or by `<machine_id>/<seat_id>` for a remote caller. A relayed `ask` is therefore woken in under 1 ms by the target's `lattice reply`. If no `ask` is waiting, the reply is delivered to the remote pane as `[reply from …]`.

### Surfaces

- Rosters (`agent.list`, `find`, `whoami`, resolve results) gain `address` (`m:w:t:p`) and `machine`.
- `lattice agents --mesh` merges rosters from every reachable machine. Machines that do not respond are reported per machine.
- `lattice machines mesh` / `mesh.peers` / `GET /api/mesh` show the routing table.
- `--machine <ref>` resolves through the same table, so a remote can use `--machine hub`.
- The Web UI pane menu shows the `m:w:t:p` address and has a **Copy target address** action.
- `LATTICE_MESH=0` disables mesh routing and the relay.

### Consequences

* **Good**, because once a remote is connected, any connected host can message, ask, read, wait on, schedule watches for, and drive the DAG of any pane on any other connected host, using one address syntax.
* **Good**, because existing `w:t:p` targets, `--machine`, and local resolution keep working unchanged.
* **Bad / Trade-off**, because a connected remote can now drive the hub's agents. Before, trust went one way (the hub drove remotes); now it goes both ways. That matches the intent, but it widens what a compromised remote can do. `LATTICE_MESH=0` turns it off.
* **Bad / Trade-off**, because relay reachability depends on the hub's poll loop. If the hub goes away, remotes lose the relayed machines within about 75 s (the peer TTL).

## Validation

- `web/tests/mesh.test.mjs`: grammar, round-trip, machine matching, relay queue, and the hub link loop.
- `web/tests/mesh-routing.test.mjs`: control-bus routing, removal of caller hints, `_from`, mesh roster, remote reply, unique-match fallback, and `--machine`.
- Manual end-to-end run: an isolated host plus a polling hub. `lattice tell hub:w1:t1:p1`, `tell x@other` (two hops through the hub), `agents --mesh`, and `machines mesh` all succeeded.
