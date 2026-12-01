# 0010. The journey of one turn

- Status: accepted on 2026-12-01. The owner answered the four rules with one addition, the flag
  that skips every permission question (ADR 0011), and no objection. Nothing in it has been run.
- Date: 2026-12-01
- Decided by: the owner. The rules were proposed by the agent.

## Context

ADR 0001, point 1.3 gives every operation one of two doors through cordis, a service or an
event. Point 1.7 makes a running agent a lifecycle unit in a scope of its own. ADR 0003 left two
questions of architecture open: how a tool call reaches its plugin, and where the permission
check sits. ADR 0007 spoke of one registry without saying who holds it.

What cordis-core 0.6.1 provides, read from its source on 2026-12-01:
- `emit` and `emit_parallel` are notifications.
- `query` asks the Observer and Responder listeners in turn and returns the first answer, or
  `Miss` when nobody answers.
- `waterfall` runs Mapper and Around listeners around a mandatory tail. An Around listener
  receives `Next`, which calls the rest of the chain.
- `waterfall_query` is a waterfall whose tail is one query.
- `Routing::Scoped` reaches the registrations of a scope, of its ancestors and of the globals.

## Decision

### The journey

A user sends a prompt, and the agent has to edit a file.

1. The UI calls `session/prompt` through the gateway. The agent plugin takes it, starts a running
   agent for that session when none is running, and answers "accepted" at once. Everything that
   follows arrives as events.
2. The agent reads the history of the session: `session/records`, provided by sessions.
3. The agent asks which tools exist: `tool/list`. Every tool plugin adds its own.
4. The agent asks the model: `llm/complete`, provided by llm.
5. The model asks for a tool. The agent dispatches `tool/call`. Permission stands in the middle.
   The plugin that owns the tool runs it and answers.
6. When the user has to be asked, permission dispatches `permission/request`. The gateway brings
   it to a UI and returns the answer.
7. At every step the agent announces a record. Sessions appends it to the JSONL log and announces
   the stored record. The gateway forwards the stored record to the UIs.
8. To cancel, the UI calls `session/cancel`, and the agent disposes the scope of the running
   agent.

### Four rules

1. **Tools go through cordis, and there is no registry.** The list of tools is a waterfall to
   which every tool plugin adds its own. A tool call is a `waterfall_query`: each tool plugin
   answers for the tools it owns and passes on the rest, the first answer wins, and when nobody
   answers the agent tells the model that the tool does not exist.
2. **The permission check is a layer in the middle.** Permission registers as an Around listener
   on `tool/call`, between the agent and the tool plugins. It allows, and calls `Next`. It
   refuses, and answers itself. Or it asks the user first, then decides. Neither the loop nor a
   tool plugin knows that permission exists. The modes of that layer are ADR 0011.
3. **The agent only announces. Sessions stores, then announces again.** A UI receives exactly
   what is on disk, in order. cordis awaits an `emit` until its listeners return, so a record is
   on disk before the agent goes on.
4. **To cancel is to dispose the scope of the running agent.** Its processes, streams and timers
   go with it (ADR 0001, point 1.7).

### The gateway is one more listener of cordis

- For a one-way `ui` event it is an Observer, and forwards the event to the clients.
- For an answerable `ui` event it is a Responder: it brings the question to a client and answers
  with the first reply it gets. With no client connected, nobody answers.
- For a `ui` service it calls on behalf of a client.

### Who provides what

| Operation | Door | Provided by | Called by |
|---|---|---|---|
| `session/create`, `session/list`, `session/records` | service, `ui` | sessions | the UIs; the agent calls `records` |
| `session/prompt`, `session/cancel` | service, `ui` | agent | the UIs |
| The records of the agent: a message, a tool call, a result, the end of a turn | event | agent | sessions |
| `session/record`: a stored record with its sequence number | event, `ui` | sessions | the gateway forwards it |
| `tool/list` | event, a waterfall | every tool plugin | agent |
| `tool/call` | event, first answer wins, permission around it | every tool plugin | agent |
| `permission/request` | event with an output, `ui` | permission | the gateway answers for a UI |
| `llm/complete` | service | llm | agent |

The names are illustrative. Each of these is one definition in `contract` (ADR 0004, section 5).

## Consequences

- ADR 0007's "one registry" is the `tool/call` event of cordis. No plugin holds a registry.
- The two questions ADR 0003 carried are answered.
- The gateway never looks an agent up. It calls `session/prompt`, which the agent provides. The
  risk noted in ADR 0001, point 1.7 is lifted.
- A new tool changes no other plugin: it adds its tools to the list and answers for its own
  names. A new permission mode changes one plugin.

## Not built

- Whether an Around listener may return without calling `Next`.
- Whether a child process started by a tool can be tied to the scope of the agent, so that a
  cancel stops a command that is still running. Rule 4 needs it. It is designed with ADR 0006.
- How a tool plugin learns which agent dispatched a call, which `run` needs for the working
  directory. Designed in the tools sprint.
