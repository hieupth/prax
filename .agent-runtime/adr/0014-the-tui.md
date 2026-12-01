# 0014. The TUI

- Status: accepted by the owner on 2026-12-01 ("đồng ý"): the target in three groups, the
  milestone of its own, and the seven rules. Nothing in it has been run. The file was renamed
  from `0014-the-minimal-tui.md` on the same day.
- Date: 2026-12-01
- Decided by: the owner

## Context

`deepseek-harness` has no TUI in its repository, so there is nothing to imitate there.

v1 (the revert branch, `crates/prax-tui`): "a PURE frontend-gateway client. Every UI fact
reaches the agent ONLY through the gateway's HTTP+SSE face; this crate boots nothing and calls
no engine". It was "a ratatui application with two interchangeable halves, both traits so the
test harness can drive everything headless: `EventSource`, where key, mouse and resize events
come from, the real crossterm stream or a scripted list in tests; and `ChatBackend`, where
turns run, the gateway client or a scripted fake in tests". It had one blocking entry for a
host that already runs a gateway, and a standalone binary. It carried a module that sanitizes
text before it is drawn. Its visual language was styled after Claude Code: a bottom input box,
markdown-rendered assistant text, tool blocks collapsed by default, a status line.

Its two largest files were `app.rs` with 2,115 lines and `render.rs` with 1,541. That is the
shape ADR 0008 rules out.

v1 also had `prax-user-sim`: "a deterministic scripted user driving the REAL stack ... with a
scripted model — zero API calls", and `prax-scenarios`: "boots the stack, drives scripted
conversations, asserts observable outcomes".

Claude Code, read on 2026-12-01 in its page on interactive mode. Its sections: keyboard
shortcuts (general controls, text editing, theme and display, multiline input, quick commands, a
transcript viewer, voice input), commands completed mid-prompt, a vim mode, command history and
a reverse search, background bash commands and a shell mode with `!`, queuing messages while it
works, prompt suggestions, notes it shows on its own, emoji shortcodes, spell checking, a `/diff`
panel, side questions with `/btw`, a task list, a session recap, waiting for a usage limit to
reset, the status of pull requests, and links to issues. Its Ctrl-C: "Interrupts a running
operation. If nothing is running, the first press clears the prompt input and a second press
exits".

## Target

The owner is right that a TUI without the ordinary comforts is not usable, and that the bar for
presentation and interaction is Claude Code. Three things in the sentence are not right.

1. **"Minimal" and "all the features" cannot both hold**, and all of it does not belong in
   milestone 1. Milestone 1 builds the TUI's skeleton right, with a first slice, and a milestone
   of its own follows at once: the TUI at the level of Claude Code. It comes before skills and
   before subagents. Nothing of milestone 1 is thrown away, because the slice is built on the
   same five parts.
2. **Most of what Claude Code's TUI shows is not a TUI feature.** It is a feature of the engine,
   with a thin face in the TUI: permission modes, plan mode, queuing a message, compacting,
   rewinding, resuming, file mentions, background commands, subagents, the task list, MCP,
   skills, hooks, the sandbox. In prax each of them is an operation marked `ui` in `contract`
   first (ADR 0004). The TUI is never the slow part; the engine is. So "the TUI has every
   feature" means "prax has every feature", which is a decision about the product, not about the
   TUI. Each of them arrives with the engine milestone that feeds it.
3. **Some of it does not apply to prax.** The account, the bill and the wait for a usage limit;
   the status of pull requests; channels; a marketplace of plugins, which Rust cannot load at run
   time (ADR 0013, rule 4); voice input, which needs a speech service; the suggestions and the
   notes, which cost extra model calls.

The lesson of v1 stands behind this: it chased parity and grew into a tree the owner called
"cồng kềnh và rối".

So three groups:

| Group | Examples | Where it lives | When |
|---|---|---|---|
| A. The TUI's own part: presentation and interaction | Input editing with history and reverse search, multiline input, an external editor, paste; themes, verbose mode, a transcript viewer, markdown, diffs, a status line; slash commands completed mid-prompt; a vim mode | In the TUI. No engine operation beyond those that exist | Its own milestone, right after milestone 1 |
| B. Features of the engine with a face in the TUI | Permission modes, queuing a message, compaction, rewind, file mentions, background commands, subagents, the task list, MCP, skills, the sandbox | An operation in `contract`, then a face in the TUI | With the engine milestone that feeds it |
| C. Not for prax | The account and the bill, pull request status, channels, a plugin marketplace, voice input | Nowhere | Never, unless the owner asks |

## Proposal

1. **A pure client with one entry.** `prax --tui` calls one function with the address and the
   token of the gateway. The TUI boots nothing and calls no engine crate (ADR 0004). There is
   no standalone binary in milestone 1.
2. **Two seams, kept from v1: the event source and the backend.** Keys come from the terminal
   or from a script. Turns run through the real gateway client or through a fake. So every
   screen and every flow can be tested without a terminal and without a gateway.
3. **Five parts, and none does the job of another.**
   - The gateway link: the only part that talks to `gateway/client`. It turns records into
     state.
   - State: plain data. The transcript, the input, the pending question, the status.
   - View: draws the state and talks to nobody.
   - Input: turns keys into intents.
   - The loop: ties the four.
4. **No business logic in the TUI.** It renders records and sends operations. It never decides
   a permission, never prepares a tool result, and never touches a file.
5. **Text that comes from the engine is untrusted.** Model output, tool output and file content
   are stripped of terminal control sequences before they are drawn. (v1 had a module for it.)
6. **What milestone 1 shows and does.** The transcript: the user's messages, the assistant's
   text as it arrives, a tool call with a one-line result. An input box. A permission question
   with allow and refuse. A status line: the model, the directory, whether a turn is running.
   Keys: Enter sends. Esc or Ctrl-C cancels a running turn. Ctrl-C again quits. This is the
   first slice of group A, on the five parts.
7. **Three kinds of test around the TUI.** The TUI headless with a fake gateway, inside
   `clients/tui`. `user-simulation`, a client that plays the user at the gateway against the
   real stack and a scripted model, with no TUI in the path. And one end-to-end run with the
   real TUI on scripted keys against a real instance.

## Details for the sprint

- Layout, colors, markdown rendering, tool blocks that expand.
- The language of the interface. v1 showed Vietnamese status sentences.
- The help screen, and the picker for `--continue`.
- The list of group A for the TUI milestone, with what each item needs from the gateway.

## Not built

- Nothing.
