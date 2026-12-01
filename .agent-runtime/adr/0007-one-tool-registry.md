# 0007. One tool registry: built-in tools in process, MCP for external servers

- Status: accepted — agreed by the owner on 2026-12-01
- Date: 2026-12-01
- Decided by: the owner

## Context

The owner asked whether the built-in tools should be plugins or "an MCP that ships with prax",
and said the two concepts are not yet distinct. They are different layers:

- A **tool** is what the model sees: a name, a description and a parameter schema. The model
  answers with a call (name and JSON arguments); prax runs it and returns the result.
- A **plugin** is how code inside the prax process is organized and started: a unit with a
  lifecycle (ADR 0001, point 1.4).
- **MCP** is a protocol (JSON-RPC) for tools that live in another process. prax is the client;
  the server is a separate program that prax asks for its tools and then calls.

The model never learns how a tool is executed. v1 already worked this way: the built-in tools
ran in process, MCP servers configured in `prax.toml` were reached over stdio, and both
registered into one registry (MCP tools as `mcp/<server>/<tool>`).

## Decision

1. Built-in tools (view, search, edit, create, run) run in process as Rust code. They are not
   an MCP server.
2. Every tool, built-in or MCP, is an entry of one registry. The agent loop advertises that
   registry and dispatches into it. Amended on 2026-12-01 with ADR 0010: the registry is the
   `tool/call` event of cordis. No plugin holds one.
3. The MCP plugin is an adapter: it connects the configured servers, lists their tools,
   registers each one and forwards calls. It is a plugin because it owns connections and child
   processes.

## Why not a bundled MCP server for the built-in tools

- Every call would cross a process and a protocol boundary, for the five most used tools.
- `run` needs what only prax has: the agent's working directory and environment, the sandbox
  applied to the child before it starts, the permission decision for this agent, and
  process-tree termination. Over MCP each of these becomes a protocol message or duplicated
  state.
- prax could not take its first turn before the server handshake.
- One uniform pipeline does not need it: the adapter in item 3 already gives that.

What a bundled server would buy is the same tools usable from other MCP clients. That stays
possible later as a thin wrapper over the same modules, and is not a v2 goal.

## Open (for the ADR 0003 review)

- Answered on 2026-12-01 with ADR 0010: no plugin owns a registry, and the permission check is
  an Around listener on `tool/call`, so built-in and MCP tools pass the same gate (ADR 0011).
- Still open, for the tools sprint: the tool trait (arguments as JSON or typed), the shape of a
  result, and how the calling agent's context reaches a tool.
