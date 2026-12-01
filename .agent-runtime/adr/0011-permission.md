# 0011. Permission

- Status: accepted by the owner on 2026-12-01
- Date: 2026-12-01
- Decided by: the owner. The owner's first decision: "nếu user cài đặt prax
  --dangerously-skip-permissions thì ko cần ai trả lời, giống như claude vậy đó".

## Context

In Claude Code, `--dangerously-skip-permissions` is "Skip permission prompts. Equivalent to
`--permission-mode bypassPermissions`" (its CLI reference, read on 2026-12-01), and its permission
modes are `default`, `acceptEdits`, `plan`, `auto`, `dontAsk` and `bypassPermissions`. v1 had a
permission policy plugin with four modes: `default`, `permissive`, `plan` and `accept-edits`.

## Decision

1. **One place checks: the permission plugin.** It is the Around listener on `tool/call`
   (ADR 0010). No other plugin decides.
2. **It has modes.** v1's names:

   | Mode | `view`, `search` | `edit`, `create` | `run` |
   |---|---|---|---|
   | `default` | passes | asks the user | asks the user |
   | `accept-edits` | passes | passes | asks the user |
   | `plan` | passes | refused | refused |
   | `permissive` | passes | passes | passes |

   Milestone 1 has `default` and `permissive`. The other two come with the milestone on
   permission modes and the trust store. An MCP tool asks in `default`, like `run`: the user did
   not write it (ADR 0018).
3. **`--dangerously-skip-permissions` selects `permissive`.** Nobody is asked. It is what lets
   `prax -p` run unattended.
4. **A question with nobody to answer it is refused.** A call never waits for ever.
5. **The flag is configuration.** `prax` puts it into the load plan as the configuration of the
   permission plugin, and holds no rule of its own (ADR 0005, rule 3).
6. **A refused call does not run.** The model gets "the user refused", and the turn goes on.
7. **Later, in the same plugin:** trust per project directory, and the answers the user asked to
   remember.

## Not decided

- Whether the flag is refused in some situations, for instance as root or without a sandbox.
  With ADR 0006.
- Whether the mode can change during a session, as v1 allowed from the TUI.
- What `plan` promises beyond refusing every change.

## Not built

- Nothing.
