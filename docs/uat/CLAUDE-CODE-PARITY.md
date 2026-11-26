# Prax vs Claude Code — feature parity

Operator-facing honesty table between prax and real Claude Code, current as
of **dev @ 63101f5** — parity Wave D (622092b) committed — plus the
uncommitted fix wave on top of it (fx4-tui-fixes: the TUI draft/queue,
input-cap, status-line, `/mode`-vs-trust and model-label repairs, alongside
the sibling wave finishing the trust/policy composition in `crates/prax`).
The earlier gates: 7f02c5f (parity Wave A, 569 tests green), 99ca562
(parity Wave B), 7789aca (parity Wave C). It exists so the frontend and the
docs can point at one place instead of guessing; the gateway's FE-A5
comment (`crates/plugins/prax-frontend-gateway/src/state.rs`) links the
approval-UX row here by name.

Statuses:

- **landed** — works today. `landed (parity-a/b/c/d)` = landed in the named
  wave commit (7f02c5f / 99ca562 / 7789aca / 622092b); before that commit
  the audit had scored it a gap. Rows updated for a wave were re-verified
  in code, not taken from the commit message.
- **in flight** — present in the uncommitted working tree of the final
  parity wave (or its parallel task), not yet gated.
- **partial** — exists, with a stated boundary.
- **missing** — not present anywhere in the committed tree.
- **roadmap** — absent, but tracked as designed backlog
  (`docs/FINDINGS-LEDGER.md` D1–D10) or as a later parity wave.

Sources: the 2026-11-25 parity audit (35-agent run: 49 gaps found, 29 P0/P1
verified), `docs/FINDINGS-LEDGER.md`, and direct greps against the tree.

## M1 boundaries (read this first)

These are the honest boundaries of this build. They are design positions
for M1, not oversights, and several rows below only make sense against
them:

1. **The sandbox defaults to honest-unconfined; `bwrap` is opt-in.** The
   preflight seam is mounted and fail-closed, and Wave C added a real
   enforceable engine (`bubblewrap`, `[sandbox] mode = "bwrap"`, refused at
   boot when the binary is absent) — but the DEFAULT mode stays
   `unconfined` with `enforced: false`, reported honestly in the tool
   output. Process-group/TOCTOU hardening is still roadmap (D6).
2. **MCP is stdio-only and tools-only.** No SSE/HTTP transports, no
   resources, no prompts — and the model can never install or modify
   servers (`configure()` refuses unconditionally).
3. **Hooks are config-declared shell templates, not an event SDK.**
   `[hooks] pre_tool` / `post_tool` templates run around every dispatch
   (parity-c); there is no programmatic hook API, no matcher grammar, and
   no marketplace shape.

Related deliberate non-features (by design, not gaps): token-level
streaming (the event stream is coarse by contract — whole tool calls and
whole assistant messages), and user-facing plugin drop-dirs (plugins are
compiled into the trusted profile).

## TUI (crates/prax-tui)

| Feature | prax status | Notes |
|---|---|---|
| Queued typing while a turn runs | landed (parity-a) | The input box stays live in `Working`; Enter queues the prompt (`App.queue`), it auto-submits on settlement, and the user's in-progress draft SURVIVES the handoff — lifted out before the queued text takes the line and back the same frame (fx4 fix: the auto-submit used to destroy the draft). The status row shows `queued: N`. Before Wave A every keystroke during a turn was dropped. |
| Slash-command surface | partial | Eleven commands in one table (`SLASH_COMMANDS`, `app.rs`): `/help`, `/clear`, `/theme`, `/compact`, `/session`, `/exit`, `/mode`, `/rewind`, `/scroll`, `/model`, `/trust`. `/clear` resets the view only; `/session` is the durable equivalent; `/mode` cycles the live policy within the trust ceiling (untrusted: the ask-shape and plan only); `/rewind` restores the latest file mutation; `/model` shows the configured route; `/trust` lifts the untrusted-workspace restriction. Still missing: `/cost`, `/init`. |
| Session resume (`--continue` / `--resume`) | landed (parity-b) | `prax-tui --continue` reopens the most recently modified session, `--resume <id>` an exact one (`prax-tui/src/main.rs`); the persisted events replay as transcript blocks and the next turn continues the log's turn ordinal (`backend.rs` reopen path). |
| Mouse capture / wheel scroll | landed (parity-b) | Capture enabled at startup, disabled on shutdown; wheel events scroll the transcript in every mode (app-tested; a real-terminal wheel check remains manual). |
| Input history recall (Up/Down) | landed (parity-b) | Up/Down recall submitted prompts in-session (draft kept; editing leaves browsing). No persistent history file; the code marks that roadmap. |
| Bracketed paste / large-paste handling | landed (parity-b) | `TermEvent::Paste` folds newlines to spaces and splices at the cursor, mid-turn included. No `[Pasted text #N]` placeholder — a large paste still lands verbatim in the single-line input. |
| @file completion | missing | No `@` trigger or path completer in the TUI. |
| Status line: context tokens / cost / branch | partial | `queued: N` first, then `model · dir · turn N/M steps · tok ~N · todo · mode`, the spinner sentence while a turn runs, and the help hint. The queued segment LEADS — appended last it was clipped off a loaded line at 80 columns (fx4 fix) — and an untrusted workspace's `⚠ chưa tin cậy` label leads right behind it in the error color (fx4 fix: it used to sit mid-line in the dim style). The model segment is the boot's RESOLVED route name, read from the `ModelClientService` slot the agent loop drives and re-seeded from the backend at attach — it can no longer disagree with what requests actually name (fx4 fix: it was a `PRAX_LLM_MODEL` seed or a literal). The token segment renders the last settled turn's summed usage when the provider reports it (`TurnReport.usage`). No cost, no git branch. |
| Transcript scrollback in Input mode + search | landed (parity-d) | Ctrl+R (or `/scroll`) opens a dedicated scroll mode: k/j or the arrows scroll, `/pattern` + Enter jumps match to match with a live count and highlights, Esc-Esc returns to Input (`render.rs`, `app.rs`). |
| Multi-line input / image paste | landed (parity-d) | Shift+Enter inserts a newline, Enter submits both, the box grows one row per line — CAPPED at `INPUT_MAX_ROWS` with the window keeping the cursor's row visible while it scrolls within the cap (fx4 fix: a cursor on an early line grew the box past the cap and crushed the transcript). Backslash continuation joins lines on submit; a paste carrying image bytes (PNG magic or a data-URL prefix) inserts a visible placeholder token that rides the prompt. |
| Theme | partial | dark/warm pair; no light theme or terminal-background detection. |
| Ctrl+C / Esc-Esc / Ctrl+R semantics | partial | Ctrl+C quits; Esc backs out of menus and best-effort cancels a running turn; Esc-Esc exits the scroll mode; Ctrl+R opens it. No double-Esc rewind, no history search. |

## Sessions and durability

| Feature | prax status | Notes |
|---|---|---|
| Durable session ledger | landed | Append-only JSONL per session; intent → fsynced barrier → dispatch → receipt per tool effect (`crates/plugins/prax-sessions/src/checkpoint.rs`); torn-tail repair, 0600/0700 file modes (R3 hardening). |
| Cross-restart resume | landed (parity-b) | The persisted log reopens into a live conversation (TUI `--continue`/`--resume` and the gateway submit path's self-heal both route through `TurnDriver::resume`). |
| Session list / attach over the gateway | partial | `POST /v1/sessions` and `POST /v1/agents` create only; event feeds are read-only (`crates/plugins/prax-frontend-gateway/src/http.rs`). No list, no attach-to-existing. |
| File-edit checkpoints / rewind | landed (parity-c) | Every intent carries a BEFORE-image (`FileSnapshot` on `OperationEvent::Intent`); `builtin/rewind` lists and restores recent mutations, and `/rewind` runs the same invoke path from the TUI (`crates/plugins/prax-builtin-tools/src/rewind.rs`). |
| Compaction | partial | `prax-compaction` plugin; auto-compact in the gateway's post-turn hook, `/compact` in the TUI (`backend.rs` resolves the `CompactorSlot`). Headless `--turn` still never compacts. |
| Token-level streaming | by design (out) | The contract streams whole tool calls and whole assistant messages, never token deltas (`turn.rs`). Claude Code's character streaming has no equivalent here on purpose. |

## Extensibility (skills, MCP, commands, hooks, config)

| Feature | prax status | Notes |
|---|---|---|
| Skills: discovery + skill tool | landed | `.prax/skills/*/SKILL.md` with frontmatter; `SkillTool` registered into the tool registry (`crates/plugins/prax-skill`). |
| Skills catalogue in the system prompt | landed (parity-a) | Catalogue summaries ride `PromptRequest.available_skills` and render as an "Available skills" block (`crates/plugins/prax-system-prompt/src/prompt.rs`); the shared catalog is threaded through boot and the agent loop with a per-step rescan. |
| Workspace instructions file (CLAUDE.md equivalent) | landed (parity-a) | `WORKSPACE_INSTRUCTIONS.md` at the workspace root, read once per driver, 8 KiB char-safe cap. Deterministic prompt order: system → workspace → skills. |
| MCP client | landed (parity-a), M1 boundaries | `[mcp.servers.<name>]` config; stdio JSON-RPC `initialize` + `tools/list`; tools register under `mcp/<server>/<tool>` and pass the executor gate and policy like every tool; a dead server fails honestly; zero servers boots byte-identical. Resources stay out by design this wave. |
| MCP server management by the model | by design (refused) | `configure()` always refuses — the model cannot install or modify servers. A security property, not a gap. |
| Custom slash commands (`.prax/commands/*.md`, `$ARGUMENTS`) | missing | The TUI menu is a fixed eleven-command const (see the TUI row); no discovery, no templating, and skills are not addressable as slash commands. |
| Hooks (pre/post tool-command scripts) | landed (parity-c) | `[hooks] pre_tool` / `post_tool` shell templates (`prax.toml`); invalid rows warn and skip; the executor runs them around every dispatch (`crates/plugins/prax-tools/src/hooks.rs`). Template-grammar boundaries as in M1 boundary 3. |
| User-level skills directory (`~/.prax/skills`) | missing | Project `.prax/skills` only. |
| Skill frontmatter `allowed-tools` | missing | Frontmatter honours name/description only. |
| Settings layering (user / project / local) | partial | One `prax.toml` from the cwd plus `PRAX_*` env overrides. No user-level file, no `prax.local.toml`, no documented merge order. |
| Per-directory workspace trust on first use | landed (parity-d) | A workspace without `<workspace>/.prax/trusted` boots the RESTRICTED posture (the plan shape with the trust's own refusal reason); the TUI status line leads with `⚠ chưa tin cậy` in the error color until `/trust` lifts the live policy through the boot's mode composition — `default` behind a gateway, `permissive` in a gateway-less boot (the operator's explicit `/trust` IS the approval; an ask posture with no asker would refuse everything closed) — and writes the marker (`crates/prax/src/config.rs`, `crates/prax/src/policy.rs`, `crates/prax-tui/src/backend.rs`). `PRAX_TRUST=1` marks trusted for CI. In flight (uncommitted sibling wave): the `ModeComposition` seam that refuses EVERY mode switch while untrusted — the ceiling survives switching; a serve boot applies the same restricted posture via the same marker read. |
| User-facing plugins (drop-dir) | by design (out) | Plugins ship compiled in the trusted profile. |

## Permissions and safety

| Feature | prax status | Notes |
|---|---|---|
| Policy engine (namespaced rules, first-match) | landed | `crates/plugins/prax-permission-policy`: exact / `ns/*` / `*` targets; a deny carries a reason the model sees. |
| Permission MODES, runtime-switchable | landed (parity-a) | Four modes — `default`, `permissive`, `plan`, `accept-edits` (`crates/prax/src/policy.rs` `KNOWN_MODES`) behind `LivePolicy` interior-swap. Switchable via `prax.toml [policy] mode`, `PRAX_MODE`, `POST /v1/mode`, and the TUI's `/mode` cycle (parity-b). An untrusted workspace boots restricted regardless of mode until `/trust` — and the `/mode` cycle holds that ceiling: while untrusted it offers the ask-shape and plan only, never a mutation-allowing posture (fx4 fix: `/mode` used to reach `accept-edits` in three presses — an undocumented second exit from the restricted posture), and after `/trust` the full cycle returns. |
| Plan mode (read-only posture) | landed (parity-a) | Shipped as one of the four policy modes. The separate model-facing affordance (a tool by which the model enters/exits planning itself) is still missing. |
| Project rules without recompiling (`[policy]` rules) | landed (parity-a) | `[[policy.rules]]` rows, first-match before the mode defaults; invalid rows warn and skip (`crates/prax/src/config.rs`). |
| Command-prefix allowlist (`Bash(npm:*)` style) | landed (parity-a) | `[policy.allow] command_prefixes`; the additive `VerdictPolicy::decide_call` is consulted by the guard chain; a non-allowlisted command still asks, and the dispatch recheck still binds the exact payload digest. |
| Human approval gate | landed | `prax-approval` + the gateway bridge: TTL, operation-digest binding, replayable at dispatch recheck. |
| Approval UX fields (scope, risk tier, decision token) + always-allow | landed (parity-d), partial — decision token + always-allow remain | The ask carries its disclosure: `scope` (the command head for `run`, the path for write/edit) and `risk` (`rm`/`git push` rate High by the shipped prefix heuristic, file effects Medium, else Low — `prax-contract/src/approval.rs`), and the gateway's pending JSON + SSE notice include both (`state.rs` `ApprovalNotice`). Still missing: a decision token, and an "always allow" decision to amortize repeated asks. |
| Sandbox enforcement | landed (parity-c), unconfined default | `[sandbox] mode = "bwrap"` runs commands under bubblewrap with the network namespace unshared unless `[sandbox] share_net`; the binary is probed at boot and an absent one refuses loudly. The DEFAULT stays `unconfined` with `enforced: false` reported honestly (M1 boundary 1); D6 tracks the follow-on hardening. |
| Secret redaction in transcripts | landed (parity-c) | A pattern-based heuristic captures secret-shaped `export KEY=value` literals per session and masks the values in ledgered summaries and tool output (`crates/plugins/prax-builtin-tools/src/redact.rs`) — stated as a heuristic, not a guarantee: unusual key names or non-CLI secrets can still leak. |
| Headless safety posture | landed (design) | A one-shot turn boots permissive (machine, no human gate); pairing the gateway with permissive is refused at boot. An untrusted workspace is restricted in every boot shape, and the restriction holds against mode switching: every switch refuses at the boot's mode composition until `/trust`, and the TUI cycle never offers a mutation-allowing posture in the first place. |

## Core loop and headless

| Feature | prax status | Notes |
|---|---|---|
| Durable react loop (turns, steps, budget) | landed | `prax-durable-react-agent-loop`; the step budget ends the turn with honest `hit_step_limit` reporting (`turn.rs`). |
| Crash recovery | landed (parity-b) | `TurnDriver::resume` recovers a stranded open turn — in-process self-heal on the gateway submit path, and the `--continue`/`--resume` reopen path. |
| Subagents (task tool) | landed (parity-c) | Task/workflow tools with a `ChildCeiling` gate; children dispatch through the bounded-parallel executor (`crates/plugins/prax-tools/src/executor.rs`), so two task calls in one assistant message no longer serialize; workflow waves run branches in parallel. |
| Per-subagent model choice | landed (parity-c) | `ChildTurnRequest.route: Option<ModelRoute>` — the delegator names the child's route; `None` keeps the runner's own (`crates/prax-contract/src/orchestration.rs`). One route table entry still (`routes.rs`). |
| Per-subagent tool restrictions | landed (parity-c) | `ChildTurnRequest.allowed_tools: Option<Vec<String>>` filters the child's tool snapshot; `None` keeps the full set. All-or-nothing ceiling on the delegation itself remains. |
| Managed background tasks (`run_in_background`) | landed (parity-c) | `builtin/run` accepts `run_in_background` — the call returns a task id immediately and `builtin/task_output` polls or fetches the output (`run.rs`, `task_output.rs`). |
| TODO tracking (TodoWrite-style) | landed (parity-c) | `builtin/todo` maintains the session task list; a `todo` session event carries it to the TUI status line (`todo done/total`) (`todo.rs`, `app.rs`). |
| Retry on provider errors | partial | Rate-limit, quota, and timeout are retried (`BackoffPolicy`); other model failures end the turn fatal. 5xx / transport-close coverage is a later wave. |
| Headless/CI surface (`-p`, JSON output, stdin) | landed (parity-b), stdin missing | `-p/--print` runs a one-shot turn whose stdout carries only the result; `--output-format json` emits one JSON object over the settled report — `{final_text, steps, turn, usage}` (`crates/prax/src/print.rs`) — with boot narration on stderr; `--turn` keeps its human-facing text. Still: no stdin, and the 300 s cap. |
| Interrupted-turn partial text preserved | partial | Assistant text lands per whole message; partial text from an interrupted turn is not guaranteed back into context. |
| Prompt caching | partial | Stable prompt digest exists (the prompt hash covers workspace and skills input); no explicit provider cache markers. |
| Fallback model chain | landed (parity-d) | `[llm] fallback_model` parses and routes the `llm` plugin's fatal-failure retry to a second model id on the same endpoint (`crates/prax/src/config.rs` `fallback_model`, the provider's `FallbackModelClient`). |
| Live per-result tool bodies in the TUI | landed (parity-d) | The streaming backend forwards driver events as they land — including the driver's `TurnEvent::ToolResult` mid-turn, which fills the streamed tool block in place — and settled reports fill remaining bodies read back from the session log (`backend.rs`). |

## Waves

- **Wave A (7f02c5f)** — queued typing, skills + workspace instructions in
  the prompt, runtime policy modes + project rules + command allowlist,
  real MCP client.
- **Wave B (99ca562)** — session resume, slash surface, input
  affordances, usage, headless json.
- **Wave C (7789aca)** — plan/TODO/rewind/redaction/bwrap/hooks/subagent
  parallelism + limits/background tasks (the safety-and-loop P1 set).
- **Wave D (622092b)** — TUI scroll mode + multi-line input + diff
  coloring + live tool bodies, layered skills + progressive disclosure,
  the fallback model chain + caching discipline, catalogue collapse, wire
  strictness, trust + approval UX; 63101f5 recorded the parity-tree
  scenario report (8/10, s8/s9 provider-429 rerun pending).
- **Fix wave (in flight, uncommitted)** — fx4-tui-fixes: the queued
  auto-submit preserves the live draft, the input-row cap keeps the
  cursor's row visible, `queued: N` leads the status line with the
  untrusted label prominent, the `/mode` cycle holds the trust ceiling,
  and the model label comes from the boot's resolved route — alongside
  the sibling wave finishing the trust/policy composition in
  `crates/prax`, and this document's status pass.
