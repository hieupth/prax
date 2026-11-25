# Prax vs Claude Code — feature parity

Operator-facing honesty table between prax and real Claude Code, current as
of **dev @ 0f17b39** — parity Wave B, mid-flight. The last gated commit is
7f02c5f (parity Wave A, 569 tests green); 0f17b39 is the operator-paused WIP
snapshot of Wave B (its prax-tui test targets did not compile at that
commit), and the wave is resumed from it. It exists so the frontend and the
docs can point at one place instead of guessing; the gateway's FE-A5 comment
(`crates/plugins/prax-frontend-gateway/src/state.rs`) links the approval-UX
gap here by name.

Statuses:

- **landed** — works today. `landed (parity-a)` = landed in the Wave A
  commit 7f02c5f; before that commit the audit had scored it a gap.
- **in flight (parity-b)** — present in the paused Wave B snapshot 0f17b39,
  verified against that commit's content; the wave is not gated yet, so
  these rows can still move.
- **partial** — exists, with a stated boundary.
- **missing** — not present anywhere in the committed tree.
- **roadmap** — absent, but tracked as designed backlog
  (`docs/FINDINGS-LEDGER.md` D1–D10) or as a later parity wave.

Sources: the 2026-11-25 parity audit (35-agent run: 49 gaps found, 29 P0/P1
verified), `docs/FINDINGS-LEDGER.md`, and direct greps against the tree.
Every "landed (parity-a)" row was re-verified in code at 7f02c5f, not taken
from the audit; every "in flight" row was verified against the committed
0f17b39 content, not the commit message.

## M1 boundaries (read this first)

These are the three largest honest boundaries of this build. They are
design positions for M1, not oversights, and several rows below only make
sense against them:

1. **The sandbox is unconfined.** The preflight seam is fully mounted and
   fail-closed, but the only enforceable mode today is `Unconfined` with
   `enforced: false`, and the tool output says so. Real OS confinement
   (bubblewrap/Landlock) is the roadmap item behind the seam.
2. **MCP is stdio-only and tools-only.** No SSE/HTTP transports, no
   resources, no prompts — and the model can never install or modify
   servers (`configure()` refuses unconditionally).
3. **No hooks yet.** There is no pre/post tool-command script surface at
   all.

Related deliberate non-features (by design, not gaps): token-level
streaming (the event stream is coarse by contract — whole tool calls and
whole assistant messages), and user-facing plugin drop-dirs (plugins are
compiled into the trusted profile).

## TUI (crates/prax-tui)

| Feature | prax status | Notes |
|---|---|---|
| Queued typing while a turn runs | landed (parity-a) | The input box stays live in `Working`; Enter queues the prompt (`App.queue`, `app.rs:280`), it auto-submits on settlement (`app.rs:433`), and the status row shows `queued: N` (`render.rs:574`). Before Wave A every keystroke during a turn was dropped. |
| Slash-command surface | partial | Exactly `/help`, `/clear`, `/theme` (`SLASH_COMMANDS`, `app.rs:24`). `/clear` resets the view only — the durable session keeps appending. No `/compact`, `/model`, `/cost`, `/resume`, `/init`, `/exit`. A table refactor is Wave B work, not yet in a commit. |
| Session resume (`--continue` / `--resume`) | missing | The CLI parses only serve or a one-shot turn (`crates/prax/src/main.rs`); every launch mints a fresh agent (`crates/prax-tui/src/backend.rs`) even though the JSONL survives. `TurnDriver::resume` exists in the contract but is wired only as an in-process self-heal in the gateway submit path. Wave B work in flight, not yet committed. |
| Mouse capture / wheel scroll | in flight (parity-b) | `EnableMouseCapture` now executes at startup and is disabled on shutdown (`main.rs:125,162`); the scroll mapping (`events.rs`) and the help-dialog promise predate it, and tests still inject scroll directly. A real-terminal wheel check remains manual. |
| Input history recall (Up/Down) | partial — in flight (parity-b) | Up/Down recall submitted prompts in-session (draft kept; editing leaves browsing — `app.rs:601-623`). No persistent history file; the code itself marks that roadmap. |
| Bracketed paste / large-paste handling | in flight (parity-b) | Paste is enabled (`main.rs:126`); `TermEvent::Paste` folds newlines to spaces and splices at the cursor, mid-turn included (`app.rs:633`). No `[Pasted text #N]` placeholder — a large paste still lands verbatim in the single-line input. |
| @file completion | missing | No `@` trigger or path completer in the TUI. |
| Status line: context tokens / cost / branch | partial | `model · dir · turn N/M steps · tok ~N · queued: N`. The token segment (parity-b WIP) renders the last settled turn's summed usage when the provider reports it — additive `TurnReport.usage` (`crates/prax-contract/src/turn.rs`); attempts already carried `TokenUsage` (`llm.rs`). No cost, no git branch. |
| Transcript scrollback in Input mode + search | roadmap (D3) | Idle `k/j` scrolling needs a dedicated scroll mode; the help text states the boundary. No Ctrl+R transcript search. |
| Multi-line input / image paste | missing | Single-line input only (paste flattens to one line — see above); no image paste. |
| Theme | partial | dark/warm pair; no light theme or terminal-background detection. |
| Ctrl+C / Esc-Esc / Ctrl+R semantics | partial | Ctrl+C quits; Esc backs out of menus and best-effort cancels a running turn (`app.rs:492-497`). No double-Esc rewind, no history search. |

## Sessions and durability

| Feature | prax status | Notes |
|---|---|---|
| Durable session ledger | landed | Append-only JSONL per session; intent → fsynced barrier → dispatch → receipt per tool effect (`crates/plugins/prax-sessions/src/checkpoint.rs`); torn-tail repair, 0600/0700 file modes (R3 hardening). |
| Cross-restart resume | missing | Same gap as the TUI row above — no code path reopens a persisted log into a live conversation after process exit. |
| Session list / attach over the gateway | partial | `POST /v1/sessions` and `POST /v1/agents` create only; event feeds are read-only (`crates/plugins/prax-frontend-gateway/src/http.rs:38-48`). No list, no attach-to-existing. |
| File-edit checkpoints / rewind | partial | The audit ledger is real, but intents store only a hash of the NEW payload — no before-image — so "undo the agent's last edit" is not reconstructible; there is no rewind surface (tool, route, or command). |
| Compaction | partial | `prax-compaction` plugin exists; auto-compact is wired only in the gateway's post-turn hook. Headless never resolves the `CompactorSlot`, and there is no `/compact` command. |
| Token-level streaming | by design (out) | The contract streams whole tool calls and whole assistant messages, never token deltas (`turn.rs`). Claude Code's character streaming has no equivalent here on purpose. |

## Extensibility (skills, MCP, commands, hooks, config)

| Feature | prax status | Notes |
|---|---|---|
| Skills: discovery + skill tool | landed | `.prax/skills/*/SKILL.md` with frontmatter; `SkillTool` registered into the tool registry (`crates/plugins/prax-skill`). |
| Skills catalogue in the system prompt | landed (parity-a) | Catalogue summaries ride `PromptRequest.available_skills` and render as an "Available skills" block (`crates/plugins/prax-system-prompt/src/prompt.rs`); the shared catalog is threaded through boot and the agent loop with a per-step rescan (`driver/turn_loop.rs:644`). Before Wave A the model never saw skill names. |
| Workspace instructions file (CLAUDE.md equivalent) | landed (parity-a) | `WORKSPACE_INSTRUCTIONS.md` at the workspace root, read once per driver, 8 KiB char-safe cap (`turn_loop.rs:747-783`). Deterministic prompt order: system → workspace → skills. |
| MCP client | landed (parity-a), M1 boundaries | `[mcp.servers.<name>]` config; stdio JSON-RPC `initialize` + `tools/list`; tools register under `mcp/<server>/<tool>` and pass the executor gate and policy like every tool; a dead server fails honestly; zero servers boots byte-identical (`crates/plugins/prax-mcp-manager`). Resources stay out by design this wave. |
| MCP server management by the model | by design (refused) | `configure()` always refuses — the model cannot install or modify servers. A security property, not a gap. |
| Custom slash commands (`.prax/commands/*.md`, `$ARGUMENTS`) | missing | The TUI menu is a fixed 3-command const; no discovery, no templating, and skills are not addressable as slash commands. |
| Hooks (pre/post tool-command scripts) | missing | No config key, no event surface, no script execution on tool events anywhere in the stack. |
| User-level skills directory (`~/.prax/skills`) | missing | Project `.prax/skills` only. |
| Skill frontmatter `allowed-tools` | missing | Frontmatter honours name/description only. |
| Settings layering (user / project / local) | partial | One `prax.toml` from the cwd plus `PRAX_*` env overrides. No user-level file, no `prax.local.toml`, no documented merge order. |
| Per-directory workspace trust on first use | missing | No trust prompt or remembered-trust store. |
| User-facing plugins (drop-dir) | by design (out) | Plugins ship compiled in the trusted profile. |

## Permissions and safety

| Feature | prax status | Notes |
|---|---|---|
| Policy engine (namespaced rules, first-match) | landed | `crates/plugins/prax-permission-policy`: exact / `ns/*` / `*` targets; a deny carries a reason the model sees. |
| Permission MODES, runtime-switchable | landed (parity-a) | Four modes — `default`, `permissive`, `plan`, `accept-edits` (`crates/prax/src/policy.rs` `KNOWN_MODES`) behind `LivePolicy` interior-swap (`lib.rs:155`). Switchable via `prax.toml [policy] mode` and `POST /v1/mode` (`http.rs:48`). A TUI key (shift+tab-style cycle) is still open — the interactive surface cannot flip modes yet. |
| Plan mode (read-only posture) | landed (parity-a) | Shipped as one of the four policy modes. The separate model-facing affordance (a tool by which the model enters/exits planning itself) is still missing. |
| Project rules without recompiling (`[policy]` rules) | landed (parity-a) | `[[policy.rules]]` rows, first-match before the mode defaults; invalid rows warn and skip (`crates/prax/src/config.rs`). |
| Command-prefix allowlist (`Bash(npm:*)` style) | landed (parity-a) | `[policy.allow] command_prefixes`; the additive `VerdictPolicy::decide_call` is consulted by the guard chain (`prax-contract/src/tool.rs:432`, `prax-builtin-tools/src/effect.rs:399`); a non-allowlisted command still asks, and the dispatch recheck still binds the exact payload digest. |
| Human approval gate | landed | `prax-approval` + the gateway bridge: TTL, operation-digest binding, replayable at dispatch recheck. |
| Approval UX fields (scope, risk tier, decision token) + always-allow | partial — known gap (FE-A5) | `ApprovalNotice` carries bridge id, summary, expiry, operation hash; scope, risk tier, and decision token have no server source yet and are not invented (`state.rs:31-49` — this row is the record that comment points at). There is also no "always allow" decision to amortize repeated asks. |
| Sandbox enforcement | partial — M1 unconfined | The preflight seam is mounted and fail-closed: enforced modes refuse with `NotEnforceable`, a refusal settles `SecurityDenied` before anything spawns, and receipts carry evidence (`prax-sandbox-linux`, `prax-builtin-tools/src/run.rs`). The only enforceable mode today is `Unconfined`, reported with `enforced: false`. Real confinement is the roadmap item; `docs/FINDINGS-LEDGER.md` D6 tracks the follow-on TOCTOU/process-group hardening that presumes it. |
| Secret redaction in transcripts | missing | Command output settles verbatim into the JSONL and is re-served by `events.json` — an `env` or `curl -H "Authorization: …"` in a turn writes secrets to the log. Mitigations bound file access only: 0600/0700 modes, the gateway token privatized in Debug with constant-time compare, and a shell state file that stores the export delta only (all R3). |
| Headless safety posture | landed (design) | A one-shot turn boots permissive (machine, no human gate); pairing the gateway with permissive is refused at boot. |

## Core loop and headless

| Feature | prax status | Notes |
|---|---|---|
| Durable react loop (turns, steps, budget) | landed | `prax-durable-react-agent-loop`; the step budget ends the turn with honest `hit_step_limit` reporting (`turn.rs`). |
| Crash recovery | partial | `TurnDriver::resume` recovers a stranded open turn in-process (gateway submit path). Nothing reopens turns after process exit. |
| Subagents (task tool) | partial | Task/workflow tools with a `ChildCeiling` gate exist, and workflow waves run children in parallel. But the plain task path is `Exclusive`-scheduled and blocks inline, so two task calls in one assistant message run strictly one after another. |
| Per-subagent model choice | missing | One route table entry; `ChildTurnLimits` carries only `max_steps`. |
| Per-subagent tool restrictions | missing | Only the all-or-nothing ceiling on the delegation itself; children see the full tool snapshot. |
| Managed background tasks (`run_in_background`) | missing | `builtin/run` is foreground-only with a 600 s ceiling (`run.rs:36`); the shell reaps the whole process group on every exit path by design, so nothing survives its command. |
| TODO tracking (TodoWrite-style) | missing | No todo tool, no session event vocabulary for a model-maintained list. |
| Retry on provider errors | partial | Rate-limit, quota, and timeout are retried; other model failures end the turn fatal. 5xx / transport-close coverage is a later wave. |
| Headless/CI surface (`-p`, JSON output, stdin) | partial — in flight (parity-b) | `-p/--print` runs a one-shot turn whose stdout carries only the result; `--output-format json` emits one JSON object over the settled report — `{final_text, steps, turn, usage}` (`crates/prax/src/print.rs`) — with boot narration moved to stderr. `--turn` keeps its human-facing text. Still: no stdin, no `--resume`/`--continue`, a fresh session per invocation, and the 300 s cap (`crates/prax/src/main.rs`). |
| Interrupted-turn partial text preserved | partial | Assistant text lands per whole message; partial text from an interrupted turn is not guaranteed back into context. |
| Prompt caching | partial | Stable prompt digest exists (the prompt hash covers workspace and skills input); no explicit provider cache markers. |
| Fallback model chain | missing | Single route; a dead provider fails the step (subject to the retry row above). |
| Live per-result tool bodies in the TUI | roadmap (D2) | Needs `TurnEvent::ToolResult` in the contract; settled turns fill bodies, failed turns do not. |

## Wave B (in flight)

Wave B was paused mid-wave and committed as a WIP snapshot (0f17b39 — its
prax-tui test targets did not compile at that commit); it is being resumed
from that snapshot. Already in the snapshot: bracketed paste, mouse capture,
in-session input history recall, token usage through the report and the
status line, the headless `-p`/JSON surface, and this document. Still open
in Wave B: session resume (`--continue`/`--resume` — TUI replay and
headless) and the slash-command table expansion (`/compact`, `/session`,
`/exit`). Waves C/D queue the rest of the audit (plan-mode model
affordance, hooks, sandbox enforcement, rewind before-images, secret
redaction, TODO tool, per-subagent route/tool limits, background tasks, 5xx
retry) — sandbox confinement and hooks are designed backlog first
(`docs/FINDINGS-LEDGER.md` D6), not direct scope.
