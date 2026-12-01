# 0001. cordis-rs is the foundation

- Status: accepted, 2026-12-01 — every point was agreed with the owner, one at a time
- Date: 2026-11-30 (rule), 2026-12-01 (review)
- Decided by: the owner. Where the agent first proposed something else, the point says so.

## Context

`README.md` line 3 defines prax as "built on cordis-rs". The v1 re-scope removed every cordis
dependency from `revert/autonomous-hardening` (`44f35b0`): 58 `Plugin`/`Service` impls became 0,
the boot became a hand-written constructor, and README line 3 was rewritten. The owner judged
this a violation of a project rule.

## Decision

The rule: prax is built on [cordis-rs](https://github.com/dshbox/cordis-rs). Removing or
bypassing the cordis runtime is not a refactor anyone may propose, and README line 3 is never
edited to match the code. Upstream versions move in lockstep: `cordis-rs` 0.11.x with
`cordis-core`, `cordis-loader` and `cordis-timer` 0.6.x (MSRV 1.88).

The second rule (owner, 2026-12-01): every plugin of prax is a cordis plugin, and nothing that
cordis already provides is hand-written. Before proposing code for boot, wiring, readiness,
timing, events or isolation, the cordis facility for it is checked and used.

The rule is settled. What follows are the points that spell it out, each with how it was
agreed.

**1.1 Every prax crate depends on `cordis-rs`** and imports `cordis::…`.
State: accepted by the owner, 2026-12-01 (option B). The agent first proposed following
upstream's split (the facade for the application, `cordis-core` for the plugins) and changed
its advice: one spelling everywhere, and the owner's rule "prax phải sử dụng cordis-rs" then
holds crate by crate. Both crates carry the same types, because `cordis-rs` re-exports
`cordis-core`.
V3 line. The crate name alone does not guarantee V3: `cordis-rs` 0.6.x is the legacy, pre-V3
line. V3 started at `cordis-rs` 0.7.0, and the current line is 0.11.x (0.11.1 was released on
2026-10-01 and brings `cordis-core` 0.6.1). The workspace therefore pins `cordis-rs = "0.11"`.
The two crates number differently: `cordis-core` 0.6.1 is V3, `cordis-rs` 0.6.x is not.
No prax manifest or source names `cordis-core`: it arrives only as a dependency of `cordis-rs`
(the owner, 2026-12-01: writing it as well would be confusing). The only other cordis crates a
prax manifest may name are `cordis-loader` (in `prax`, point 1.2) and `cordis-timer` (in a crate
that creates timers, point 1.8).

**1.2 Boot goes through `cordis-loader`.** `prax` builds the load plan (one entry per plugin: a
key, its configuration, an enabled flag), resolves each key to a plugin, runs the plan, and
keeps the returned `FiberHandle`s. There is no Host crate (the old `prax-core`).
State: decided by the owner, 2026-12-01, over the agent's advice. The agent recommended
spawning the plugins directly from a hand-written list. The owner's rule: "tất cả plugins của
prax đều là cordis plugin, nên boot phải hoàn toàn thông qua cordis-loader. Không tự viết bất
cứ thứ gì mà cordis đã cung cấp".
Consequences: `prax` names a third cordis crate, `cordis-loader` 0.6; a plugin's configuration
is JSON on the plan (its Rust type converts through serde); every plugin has a resolve key; a
plugin can be disabled in configuration without a code change.
Amended on 2026-12-01 with ADR 0013, at the owner's objection to the agent's rule that kept the
list of plugins in code: the plan is a plugin tree in the configuration, layered over the plan
shipped in the binary, and a row may only name a plugin compiled into the binary.
Two small pieces stay the application's, because cordis provides no API for them by design:
what to do about an entry that failed after the plan has loaded, and the order of disposal at
shutdown (cordis calls this application policy). Not run yet.

**1.3 How plugins talk to each other.** Plugins never import each other. An operation between
plugins is defined once in `contract` and goes through cordis under one of two doors:
- a **service**, when the operation needs one provider, must let a consumer wait for it, and
  calls the provider directly (sessions, shell, LLM);
- an **event**, when many plugins may answer, many must be told, or a step has to be inserted in
  the middle (tool calls, notifications to the UIs).
State: accepted, 2026-12-01, as the owner's design. Every operation keeps one definition; when
a plugin registers, it registers each operation as a service or as an event, by the plugin's
nature. Two conditions (the agent's, agreed): an operation is registered under one door at a
time, and the choice lives in the plugin's code, not in configuration, because the door decides
the guarantees. A door change is recorded as a line in an ADR.
Amended on 2026-12-01 with ADR 0004, part 6, the owner agreeing: the door is said once, on the
operation's definition in `contract`, and the definition may also say that a UI may use the
operation. The two conditions stand. Not run.
What separates the doors, read from cordis-core's source: a service refuses a second provider
(`DuplicatePublication`), can be declared as a dependency (`InjectSpec::require`), and a call
touches only the provider. An event path is open to every listener and gives no readiness
dependency.
How it was reached: the agent first proposed services for requests and events for
notifications, then three rules by shape. The owner ruled out direct imports, proposed two
doors with the caller choosing, and rejected the agent's "contract doubles" argument, which was
wrong: one definition can serve both doors.
Small glue in `contract` (one generic slot type) lets one definition serve both doors. Cordis
does not provide it, and none of this has been run. `contract` grows with the number of
operations (v1: 22 services, 4,927 lines).

**1.4 Only something with a lifecycle is a plugin** (processes, files, sockets, connections
that need cleaning up). Pure logic such as view, search and edit is an ordinary module,
registered by a thin plugin.
State: accepted by the owner, 2026-12-01.

**1.5 Readiness belongs to cordis.** A plugin declares the services it needs; cordis keeps it
Pending until they exist and activates it by itself when they appear. Nothing is probed by hand
(v1 kept a probe list that drifted from the code).
State: accepted, 2026-12-01, as the owner's decisions with the agent's clarifications.
- Where the declaration lives (owner): in a file of the plugin's own. The agent's reading: each
  plugin has one `config.rs` holding two different things, the list of the services it needs
  (fixed, part of the code) and the type of its operator configuration (values that come from
  `prax.toml`). The plan does not repeat the list.
- What `prax` does while plugins are still waiting (owner: wait 5 seconds, retry 5 times, then
  error). Clarified: there is nothing to retry. A waiting plugin has not failed and is not
  reloaded; cordis activates it as soon as the service appears. The loop is a wait of at most
  25 seconds that checks every 5 seconds and prints what it is waiting for. It runs only when
  some plugin is waiting, so a boot where every plugin is Active goes on at once. All waiting
  plugins share the one deadline.
- The same 25 seconds bound a plugin that hangs while starting. Past the deadline the boot
  fails: cordis disposes the plugins already started, and `prax` reports the plugin and the
  services it still misses.
Not run. A running agent that starts after the boot (point 1.7) is not part of this wait.

**1.6 Teardown.** Plugins are disposed in reverse start order: the plugin that started last
stops first. A plugin that fails to stop does not hold the others back; the failures are
reported at the end. Ctrl-C takes the same path (v1 left Ctrl-C out).
State: accepted by the owner, 2026-12-01. One default was agreed: leaving has a time limit of
10 seconds, and past it `prax` names the plugin that is stuck and exits anyway. The limit
exists because disposal in cordis is cooperative and waits for a plugin's tasks to return.
Whether Ctrl-C stops a running turn at once or waits for it is a UI behaviour, left to
ADR 0004.

**1.7 A session is data; a running agent is a cordis lifecycle unit.** A session is what is
stored on disk. A running agent owns processes, streams, timers and pending questions, so it
starts as a plugin instance in a scope of its own, and disposing it cleans all of that up. A
subagent runs in a child scope of its parent.
State: accepted by the owner, 2026-12-01 (option Q). The agent first proposed that both were
plain data inside single-instance plugins, with each plugin keeping its own per-agent
bookkeeping. Withdrawn: that is hand-writing what cordis provides, and it contradicts point
1.4, since an agent has a lifecycle. v1 did it the data way and carried four
single-implementor traits for agent lifecycle (`AgentRegistry`, `ChildExecutor`,
`ChildTurnRunner`, `SubagentInterrupt`), and its red-team report listed a cancel that did not
stop a running shell command.
The owner also decided that sessions are stored as JSONL in the style of deepseek-harness. That
format is ADR 0009's subject.
Kept as known risks: more concepts to read; scopes have not been run, least of all with many
agents at once; starting an agent at run time calls `spawn` on the scope directly rather than
through the loader, which the agent reads as a boot-only rule (the owner did not object); a map
from agent to handle is still kept, so the gateway can find an agent.
Amended on 2026-12-01 with ADR 0010: the gateway no longer looks an agent up. It calls
`session/prompt`, which the agent provides.

**1.8 Timers created by plugin code go through `cordis-timer`** (`ctx.sleep`, `ctx.timeout`,
`ctx.interval`), not `tokio::time` directly.
State: the owner's proposal, 2026-12-01. The agent had proposed plain tokio time and withdrew
it after reading cordis-core's source: a task started with `Context::run` is cooperative — when
the plugin's generation closes, cordis runs the task's cleanups and then waits for the task to
return, and never kills it. A raw tokio sleep is not woken by that drain, so teardown waits out
the timer. `cordis-timer` registers every timer as a generation cleanup, so a pending sleep
resolves with `TimerCancelled` at once.

## Consequences

- A change that removes cordis no longer compiles.
- Plugins live by cordis's lifecycle model: `prepare`/`apply`, Pending until required services
  exist, explicit `dispose` (there is no runtime-wide shutdown call).
- `cordis-timer` is tokio time underneath, so the application still enables tokio's `time`
  feature. It only wakes the waiter: closing a process or a connection is the plugin's own
  cleanup (`ctx.effect`). Timers inside third-party crates stay theirs.
- An operation registered as an event cannot be waited for at boot; if no plugin answers it,
  the caller finds out at the first call.
- A running agent is disposed as a unit: its processes, streams and timers go with it.
- None of this has been run yet; the first sprint confirms it.
