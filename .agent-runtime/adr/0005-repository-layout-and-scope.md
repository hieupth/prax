# 0005. Repository layout and scope

- Status: the tree and rules 1 to 4 were accepted by the owner on 2026-12-01. Rule 5 and rule
  6 are the agent's defaults, put to the owner with the tree and not objected to. Amended on
  2026-12-02 with ADR 0017: the crate `automation` is named `orchestration`.
- Date: 2026-12-01
- Decided by: the owner (groups, scope, tree, rules 1 to 4). Placement of MCP, sandbox and
  permission was delegated to the agent ("ở vị trí thích hợp").

## Context

The owner wants a structure that is easier to manage. v1 had 23 crates in a flat layout: five
under 450 lines, while `prax-contract` reached 4,927 lines and `prax` 4,737. The owner's first
proposal was `core/{prax,contract,api}`, `plugins/agent`, `plugins/automation`, `plugins/ui` and
`test/user-simulation`.

## Decision

```
crates/
  core/
    contract/     each operation is defined once: its door and, optionally, a `ui` mark
    prax/         CLI, configuration, one cordis load plan
  plugins/
    agent/        the loop, the instruction files, skills (ADR 0010, ADR 0012, ADR 0016)
    tools/
      aci/        view, search, edit, create
      shell/      run and the process engine
      mcp/        MCP servers as tools
    runtime/      sessions, llm, permission, sandbox
    orchestration/ subagents, workflows (named `automation` until 2026-12-02)
    gateway/      every UI reaches the agent only through it (ADR 0004)
      protocol/   the shapes of the messages on the wire
      client/     the library a program uses to talk to the gateway
      server/     the host half: the cordis plugin, HTTP + SSE
  clients/
    tui/
  test/
    user-simulation/
    scenarios/
```

MCP, sandbox and permission are all part of v2.

Rules:

1. **A dependency goes one way only.**
   - `contract` depends on no crate of prax.
   - Every plugin depends on `contract` and cordis (`cordis-rs`, ADR 0001, point 1.1). No
     plugin imports another plugin.
   - A client (`clients/tui`, `test/*`) depends on `contract` and on `gateway/client`, on no
     other plugin crate and on no engine crate.
   - Inside the gateway group, `protocol` depends on `contract`, `client` on `protocol`, and
     `server` on `protocol` and cordis.
   - `core/prax` depends on cordis, `cordis-loader`, the plugins as a boot list, and
     `clients/tui` for the `--tui` entry (ADR 0004).
2. **`contract` holds definitions only**: no behaviour, no I/O.
3. **`core/prax` stays thin**: the CLI, the configuration, the load plan, and the `--tui` entry.
   No policy and no hand-written wiring.
4. **One crate per group.** It is split when a module needs dependencies of its own or outgrows
   the group. `tools` starts as three crates, because the process engine and MCP carry their
   own I/O risk. `gateway` starts as three, because its host half and its client half must
   never be compiled together, and the protocol has to be importable by a client (ADR 0004).
5. `test/*` is outside `default-members`, so a bare `cargo build` at the root skips it. (The
   agent's default.)
6. The macro of ADR 0004 lives in `contract`, with no crate of its own; it gets one only if a
   procedural macro turns out to be necessary. (The agent's default.)

## Consequences

- The directory tells the layer: what a crate may depend on can be read from its path.
- The small-crate habit of v1 does not return by default; splitting later is cheap.
- The sizes that made v1 hard to manage (the contract and the application crate) are bounded by
  rules 2 and 3, not by the layout.
- Nothing has been built in this layout.
