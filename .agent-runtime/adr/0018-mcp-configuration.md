# 0018. MCP configuration

- Status: accepted by the owner on 2026-12-02 ("đồng ý"), all ten rules. Nothing in it has
  been run.
- Date: 2026-12-02
- Decided by: the owner

## Context

ADR 0007 already decides that the MCP plugin is an adapter and that its tools pass the same
gate as the built-in ones. ADR 0010 decides how a tool is reached. This ADR is about the
servers: who configures them, and what they may influence.

v1 (the revert branch, `crates/plugins/prax-mcp-manager`): "MCP stdio servers from the
operator's `prax.toml` configuration". "The server list comes from the operator's `prax.toml`
only (`prax.toml [mcp.servers]` through the boot) — never from the model: nothing client-facing
reaches `McpManagerService::configure`, so the model cannot install or modify servers." "A
server that fails to start (spawn failure, hung or broken handshake) is DROPPED with a warning
the boot prints — one broken server never fails the stack, and never fails silently. Tools-only
this wave: resources stay out, and a dead server's tool call settles as an honest failure (no
reconnect)." "Names: a server or tool name must match `^[A-Za-z0-9_.-]{1,64}$` ... a violating
server is not started, a violating tool is skipped, and the warning repr-escapes the offending
name so control characters cannot forge log lines. Environment: a server process receives a
curated allowlist of environment-setup variables by default ..., then its configured `env` on
top — the operator's full environment passes only with the per-server `inherit_env = true`
opt-in, never by default." Its tools were "named `mcp/<server>/<tool>` ... bounded: a schema
over 32 KiB skips the tool with a warning, and at most 128 tools register". "The shipped
postures carry no `mcp/*` rule ... anything unruly falls to the default deny."

`deepseek-harness` at `39163dd` (`packages/mcp/README.md`, read on 2026-12-02): a client that
connects "one MCP server", exposes "its tools and instructions", and provides "its resource
operations"; a manager that runs "a settings-driven fleet of mcp-client instances: live
add/edit/enable/disable/delete, status, restart, probe"; and a package for resources. "MCP tools
and prompt text appear only for callers with a configured server in scope."

## Decision

1. **MCP servers are configuration, and the operator writes it.** The list is in `prax.toml`
   and reaches the MCP plugin through the plan (ADR 0013). The model never installs or changes
   a server: nothing the model can call reaches that configuration. (v1.)
2. **The MCP plugin is one tool plugin among the others** (ADR 0007, ADR 0010). It adds the
   tools of each server to the list as `mcp/<server>/<tool>`, and it answers for them when they
   are called.
3. **An MCP tool passes the same gate, and in the `default` mode it asks.** The user did not
   write that tool. (v1: "anything unruly falls to the default deny".)
4. **A broken server never fails prax, and never fails silently.** A server that does not start
   is dropped with a notice, and the rest works. A call to the tool of a dead server returns an
   honest failure. (v1.) Connecting again after a server dies comes later;
   `deepseek-harness` reconnects with a backoff.
5. **The boot does not wait for a server.** The tools of a server appear once it is connected,
   because the agent asks for the list before every request (ADR 0010).
6. **A server process gets a curated environment, never the whole environment of the
   operator.** A small allowlist and what is configured for that server. The whole environment
   only by an explicit choice for that server. (v1.) This is the rule of ADR 0015, that a
   secret goes in and never out. A server is a program from elsewhere.
7. **Names are checked.** A server or tool name must match a safe pattern. A violating server is
   not started, a violating tool is skipped, and a notice escapes the name, so that control
   characters cannot forge a line in a log. (v1.)
8. **A server runs outside the sandbox, and what it may influence is bounded.** It is a program
   the operator chose, as prax is. Its tools still pass the gate. In this scope a server brings
   tools only. Its resources stay out, and so do its instructions for the prompt, which is text
   that would reach the model without passing for a tool result. (v1.)
9. **stdio in this scope.** A server is a child process over its pipes, as in v1. A server on
   the network comes later, with its credentials.
10. **Where it lives:** `plugins/tools/mcp`.

## Not now

Each arrives on the owner's word, with a line here: adding, disabling or restarting a server
from the UI, which `deepseek-harness` has a manager for; resources; the instructions of a
server; connecting again after a death; a server on the network.

## Details for the sprint

- The section and the keys of `prax.toml`.
- The bounds: how many tools, and the size of a schema (v1: 128 tools, 32 KiB).
- How a variable in the environment of a server refers to a secret.
- Which crates speak MCP from Rust.

## Not read, not built

- Not read in `deepseek-harness`: the READMEs of its three MCP packages and its note on
  reconnecting.
- Not built: anything.
