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
compiled into the binary).

## TUI (crates/prax-tui)

| Feature | prax status | Notes |
|---|---|---|
| Queued typing while a turn runs | landed (parity-a) | The input box stays live in `Working`; Enter queues the prompt (`App.queue`), it auto-submits on settlement, and the user's in-progress draft SURVIVES the handoff — lifted out before the queued text takes the line and back the same frame (fx4 fix: the auto-submit used to destroy the draft). The status row shows `queued: N`. Before Wave A every keystroke during a turn was dropped. |
| Slash-command surface | partial | Eleven commands in one table (`SLASH_COMMANDS`, `app.rs`): `/help`, `/clear`, `/theme`, `/compact`, `/session`, `/exit`, `/mode`, `/rewind`, `/scroll`, `/model`, `/trust`. The menu is type-to-filter, Claude-Code-like: characters typed after `/` narrow the visible rows by case-insensitive name prefix (the filter is the input line, so it renders live), Backspace edits it (popping the `/` returns to Input), Esc clears it, Up/Down move within the filtered rows, and Enter runs the exact name match or the selected filtered row — nothing matches and Enter is inert (`filtered_slash_rows`, one source for the key handling and the renderer). `/clear` resets the view only; `/session` is the durable equivalent; `/mode` cycles the live policy and does NOT cycle at all while the workspace is untrusted — one honest note ("chưa thể đổi chế độ quyền trước khi /trust") until `/trust`, and the help row names that requirement; `/rewind` restores the latest file mutation; `/model` shows the configured route; `/trust` records the directory in the operator-level trust store, lifts the restriction in-session, and its confirmation carries the boot note's caveat (withheld MCP servers and hooks start on the NEXT boot). Still missing: `/cost`, `/init`, Tab completion. |
| Session resume (`--continue` / `--resume`) | landed (parity-b, 2b) | Entry points since 2b: `prax --tui [--continue | --resume <id>]` (the stack boots in-process, the gateway on an ephemeral loopback port) and the standalone `prax-tui [--continue | --resume <id>]` against a RUNNING gateway (endpoint from `PRAX_PORT`, default 7481, and `PRAX_GATEWAY_TOKEN`). The TUI is a pure gateway client: every fact crosses HTTP + SSE through `prax-gateway-client`; the crate boots no stack and calls no engine. Reopen pages the session's stored events (`GET /v1/sessions/{id}/events.json`), replays them as transcript blocks, and BINDS a new agent to the session (`POST /v1/sessions/{id}/agents` — the reopened conversation's door: turns admitted through the bound agent append to THAT session, the next ask continues it, and a stranded turn self-heals through the gateway's submit path exactly as for a minted agent). The streamed turn dedupes against the replay cursor, so nothing lands twice. |
| Mouse capture / wheel scroll | landed (parity-b) | Capture enabled at startup, disabled on shutdown; wheel events scroll the transcript in every mode (app-tested; a real-terminal wheel check remains manual). |
| Input history recall (Up/Down) | landed (parity-b) | Up/Down recall submitted prompts in-session (draft kept; editing leaves browsing). No persistent history file; the code marks that roadmap. |
| Bracketed paste / large-paste handling | landed (parity-b) | `TermEvent::Paste` folds newlines to spaces and splices at the cursor, mid-turn included, and is sanitized AT INSERTION (`sanitize_terminal_text`) — the input line renders every frame, so an OSC/CSI payload in a paste can never sit raw on it (plain multi-line Vietnamese pastes are byte-identical). No `[Pasted text #N]` placeholder — a large paste still lands verbatim in the single-line input. |
| @file completion | missing | No `@` trigger or path completer in the TUI. |
| Status line: context tokens / cost / branch | partial | `queued: N` first, then `model · dir · turn N/M steps · tok ~N · todo · mode`, the spinner sentence while a turn runs, and the help hint. The queued segment LEADS — appended last it was clipped off a loaded line at 80 columns (fx4 fix) — and an untrusted workspace's `⚠ chưa tin cậy` label leads right behind it in the error color (fx4 fix: it used to sit mid-line in the dim style). The model segment is the gateway's resolved route, read live over the wire (`GET /v1/mode`'s `model` field, re-seeded at attach and after every switch or trust) — it can no longer disagree with what requests actually name. The token segment renders the last settled turn's summed usage when the provider reports it (`TurnReport.usage`). No cost, no git branch. |
| Transcript scrollback in Input mode + search | landed (parity-d) | Ctrl+R (or `/scroll`) opens a dedicated scroll mode: k/j or the arrows scroll, `/pattern` + Enter jumps match to match with a live count and highlights, Esc-Esc returns to Input (`render.rs`, `app.rs`). |
| Multi-line input / image paste | landed (parity-d) | Shift+Enter inserts a newline, Enter submits both, the box grows one row per line — CAPPED at `INPUT_MAX_ROWS` with the window keeping the cursor's row visible while it scrolls within the cap (fx4 fix: a cursor on an early line grew the box past the cap and crushed the transcript). Backslash continuation joins lines on submit; a paste carrying image bytes (PNG magic or a data-URL prefix) inserts a visible placeholder token that rides the prompt. |
| Theme | partial | dark/warm pair; no light theme or terminal-background detection. |
| Ctrl+C / Esc-Esc / Ctrl+R semantics | partial | Ctrl+C quits; Esc backs out of menus and best-effort cancels a running turn; Esc-Esc exits the scroll mode; Ctrl+R opens it. No double-Esc rewind, no history search. |
| Terminal escape injection from model/tool text | landed (security fix) | Every model- or tool-supplied string passes `sanitize_terminal_text` (`crates/prax-tui/src/sanitize.rs`) at the transcript choke points before it can render: the `Transcript` insertion methods (`blocks.rs`), the streamed/settled body fills in `app.rs`, and `tool_body`/`summarize_arguments` in `backend.rs` sanitize BEFORE any truncation. Whole escape sequences (CSI, OSC/DCS/PM/APC/SOS, stray ESC pairs) are removed so no parameter garbage survives; C0 controls except newline/tab and the C1 range (including the 8-bit CSI U+009B) are dropped; typed Vietnamese, emoji and box-drawing pass byte-identical. The live-probed leak (OSC 52 clipboard write, title change, `CSI 6n` through `--resume` replay and the live stream) is covered by rendered-buffer tests in `tests/visual.rs`. |

## Sessions and durability

| Feature | prax status | Notes |
|---|---|---|
| Durable session ledger | landed | Append-only JSONL per session; intent → fsynced barrier → dispatch → receipt per tool effect (`crates/plugins/prax-sessions/src/checkpoint.rs`); torn-tail repair, 0600/0700 file modes (R3 hardening). |
| Cross-restart resume | landed (parity-b) | The persisted log reopens into a live conversation (TUI `--continue`/`--resume` and the gateway submit path's self-heal both route through `TurnDriver::resume`). |
| Session list / attach over the gateway | landed (2b) | `GET /v1/sessions` lists durable sessions newest-first; `POST /v1/sessions` and `POST /v1/agents` mint fresh; `POST /v1/sessions/{id}/agents` binds a NEW agent to an EXISTING session — attach-to-existing is exactly that bind (404 unknown session), the reopen path's door (`crates/plugins/prax-frontend-gateway/src/http.rs`). |
| File-edit checkpoints / rewind | landed (parity-c) | Every intent carries a BEFORE-image (`FileSnapshot` on `OperationEvent::Intent`); `builtin/rewind` lists and restores recent mutations, and `/rewind` runs the same invoke path from the TUI (`crates/plugins/prax-builtin-tools/src/rewind.rs`). |
| Compaction | partial | `prax-compaction` plugin; auto-compact at the agent loop's turn boundary — the boot hands the compactor to the driver as a constructor argument in every posture, so every surface (TUI, headless `--turn`, child turns, gateway) sees the marker without carrying a trigger of its own; `/compact` in the TUI rides the gateway's compact route over the boot-wired compactor. |
| Token-level streaming | by design (out) | The contract streams whole tool calls and whole assistant messages, never token deltas (`turn.rs`). Claude Code's character streaming has no equivalent here on purpose. |

## Extensibility (skills, MCP, commands, hooks, config)

| Feature | prax status | Notes |
|---|---|---|
| Skills: discovery + skill tool | landed | `.prax/skills/*/SKILL.md` with frontmatter; `SkillTool` registered into the tool registry (`crates/plugins/prax-skill`). |
| Skills catalogue in the system prompt | landed (parity-a) | Catalogue summaries ride `PromptRequest.available_skills` and render as an "Available skills" block (`crates/plugins/prax-system-prompt/src/prompt.rs`); the shared catalog is threaded through boot and the agent loop with a per-step rescan. |
| Workspace instructions file (CLAUDE.md equivalent) | landed (parity-a), trust-gated (fx1) | `WORKSPACE_INSTRUCTIONS.md` at the workspace root, 8 KiB char-safe cap. Deterministic prompt order: system → workspace → skills. Both workspace-derived blocks are injected ONLY while the boot's trust fact says trusted (re-read at every step, so they appear from the first step after a mid-session `/trust`; the file is read at the first trusted step, once), and the restricted posture refuses `skill/*` with the trust reason — an untrusted boot injects nothing the workspace controls. |
| MCP client | landed (parity-a), M1 boundaries | `[mcp.servers.<name>]` config; stdio JSON-RPC `initialize` + `tools/list`; tools register under `mcp/<server>/<tool>` and pass the executor gate and policy like every tool; a dead server fails honestly; zero servers boots byte-identical. Resources stay out by design this wave. Hardening (fix round f2c): server and tool names must match `^[A-Za-z0-9_.-]{1,64}$` and are never the reserved path components `.`/`..` (server names included — a reserved name used to reach the spawn path and could have yielded `mcp/./x` registry names) — violators are skipped at configure with a warning that repr-escapes the offending name, never registered; a server process receives an environment-setup allowlist only (`PATH`, `HOME`, locale, temp/XDG dirs, proxies, CA bundles — `INHERITED_ENV_ALLOWLIST` in `crates/plugins/prax-mcp-manager/src/lib.rs`) plus its configured `env` entries on top, and the operator's full environment only with the per-server `inherit_env = true` opt-in. |
| MCP server management by the model | by design (refused) | `configure()` always refuses — the model cannot install or modify servers. A security property, not a gap. |
| Custom slash commands (`.prax/commands/*.md`, `$ARGUMENTS`) | missing | The TUI menu is a fixed eleven-command const (see the TUI row); no discovery, no templating, and skills are not addressable as slash commands. |
| Hooks (pre/post tool-command scripts) | landed (parity-c) | `[hooks] pre_tool` / `post_tool` shell templates (`prax.toml`); invalid rows warn and skip; the executor runs them around every dispatch (`crates/plugins/prax-tools/src/hooks.rs`). Template-grammar boundaries as in M1 boundary 3. |
| User-level skills directory (`~/.prax/skills`) | missing | Project `.prax/skills` only. |
| Skill frontmatter `allowed-tools` | missing | Frontmatter honours name/description only. |
| Settings layering (user / project / local) | partial | One `prax.toml` from the cwd plus `PRAX_*` env overrides — and now honored by the TUI too: it reads the file from the workspace root it boots over (the launch directory) through the same loader as the CLI, with the same trust gate (trusted: policy rules, mode, command prefixes, hooks, sandbox mode, MCP servers apply; untrusted: withheld, restricted posture — fix round 5; the TUI boot used to ignore the operator's file entirely). The SECURITY-posture keys fail closed since fx1: an unknown permission mode (`prax.toml [policy] mode` or `PRAX_MODE`, including wrong-case values like `"Plan"`) and an invalid `[[policy.rules]]` row REFUSE the boot with an error naming the file, the key or row, and the accepted values — they used to warn and degrade to the posture default (permissive headless) or skip the deny row, the dangerous direction. Unrelated typos (sandbox mode, mcp/hooks rows) keep warn-and-skip; a legacy `[selector]` section is ignored with a removal warning (the step selector was removed — the full tool set is advertised). No user-level settings file, no `prax.local.toml`, no documented merge order. |
| Per-directory workspace trust on first use | landed (parity-d), relocated (fx1) | Trust lives OUTSIDE the workspace now, in the operator-level store `${XDG_CONFIG_HOME:-$HOME/.config}/prax/trusted.toml` — a sorted, deduplicated, human-editable `trusted = [...]` list of CANONICAL launch directories (pid-unique staging file + rename, the whole read-modify-write serialized against concurrent prax processes by an exclusive flock on the store file — a fixed staging name and no lock once let two concurrent `/trust`s lose one directory or fail outright), keyed on the directory `prax.toml` was loaded from, NEVER a root read out of that gated file. The retired in-workspace `<workspace>/.prax/trusted` marker is no longer consulted (it was self-defeating: a hostile repo could ship its own proof of trust, plain or as a symlink, and boot fully trusted, spawning its `[mcp.servers]` at boot); one-time migration: run `/trust` once. An unrecorded launch directory boots the RESTRICTED posture (reads + todo only — skills refuse too, skill bodies are workspace text); the TUI status line leads with `⚠ chưa tin cậy` in the error color until `/trust` persists the record FIRST (a failed write leaves the session fully restricted — the old lift-first order left a permissive session behind an error) and then lifts the live policy through the boot's mode composition — `default` behind a gateway, `permissive` in a gateway-less boot — with a success note carrying the next-boot caveat for withheld MCP servers and hooks (`crates/prax/src/config.rs`, `crates/prax/src/policy.rs`, `crates/prax-tui/src/backend.rs`). `PRAX_TRUST=1` (exact) still marks trusted for CI. Without a configuration home (neither `XDG_CONFIG_HOME` nor `HOME` set) there is no store: nothing is trusted and the trust lift refuses without writing — the resolution never falls back to the launch directory — and `PRAX_TRUST=1` is the explicit opt-in there too. A symlinked alias of a trusted directory resolves to the same key; a different directory stays untrusted. |
| User-facing plugins (drop-dir) | by design (out) | Plugins ship compiled into the binary. |

## Permissions and safety

| Feature | prax status | Notes |
|---|---|---|
| Policy engine (namespaced rules, first-match) | landed | `crates/plugins/prax-permission-policy`: exact / `ns/*` / `*` targets; a deny carries a reason the model sees. |
| Permission MODES, runtime-switchable | landed (parity-a), f1-hardened | Four modes — `default`, `permissive`, `plan`, `accept-edits` (`crates/prax/src/policy.rs` `KNOWN_MODES`) behind `LivePolicy` interior-swap. Switchable via `prax.toml [policy] mode`, `PRAX_MODE`, `POST /v1/mode`, and the TUI's `/mode` cycle (parity-b). An untrusted workspace boots restricted regardless of mode until `/trust` — and `/mode` holds that ceiling by offering NOTHING while untrusted (one honest note; the old two-stop restricted cycle advertised switches the composition refuses), the full cycle returning after `/trust`. Behind a gateway the `permissive` switch refuses at ANY point (fx1: `POST /v1/mode {"mode":"permissive"}` on a live serve boot answered 200 and converted the listener into auto-approve — the posture the boot itself refuses; the route now answers 400 with that reason, `builtin/run` keeps asking); gateway-less boots keep permissive. An unknown mode name in the file or `PRAX_MODE` refuses the boot outright (see the settings row). |
| Plan mode (read-only posture) | landed (parity-a) | Shipped as one of the four policy modes. The separate model-facing affordance (a tool by which the model enters/exits planning itself) is still missing. |
| Project rules without recompiling (`[policy]` rules) | landed (parity-a), fail-closed (fx1) | `[[policy.rules]]` rows, first-match before the mode defaults. An invalid row (unknown effect, wildcard misuse, non-string field) REFUSES the boot naming the file, the row, and the accepted effects — the old warn-and-skip let the write a mistyped deny row was meant to block run. |
| Command-prefix allowlist (`Bash(npm:*)` style) | landed (parity-a), f2a/r3-hardened | `[policy.allow] command_prefixes`; the additive `VerdictPolicy::decide_call` is consulted by the guard chain; a non-allowlisted command still asks, and the dispatch recheck still binds the exact payload digest. The allowlist auto-approves only lines it can PROVE safe: every simple command under the same prefix, no command/process substitution, and — since the live-probe fix rounds — no unquoted shell redirection in any simple command (`git status >> ~/.bashrc` used to run ask-free; it now asks, with the ask naming the redirection) and no `git` exec surface (`-c`/`--config-env`/`--exec-path` and a `config` subcommand used to ride a `git ` prefix — they now ask — and the r3 round extends the check across the WHOLE line: the exec switches `--exec`, `--exec-path`, `--tree-filter`/`--index-filter`/`--msg-filter`/`--env-filter`, `--extcmd`, `--sendmail-cmd`, `--upload-pack`/`--receive-pack`, `ext::` transport URLs, and the `submodule … foreach`/`bisect … run`/`filter-branch`/`send-email` forms used to ride it too; they now ask, naming the surface). The stated trust boundary: a prefix trusts that program's whole execution surface, and the git check is that named blocklist rather than a proof — the hooks `git commit` runs, the aliases/helpers already installed in the user's gitconfig, and anything the list does not name ride a bare `git ` prefix (`sh`/`python`/`node`/`make`/`npm` run arbitrary code outright) — prefer full-command prefixes (`git status`, `git commit `, `git log `, `git diff`) for anything stronger. |
| Human approval gate | landed | `prax-approval` + the gateway bridge: TTL, operation-digest binding, replayable at dispatch recheck. |
| Approval UX fields (scope, risk tier, decision token) + always-allow | landed (parity-d), partial — decision token + always-allow remain | The ask carries its disclosure: `scope` (the command head for `run`, the path for write/edit) and `risk` (`rm`/`git push` rate High by the shipped prefix heuristic, file effects Medium, else Low — `prax-contract/src/approval.rs`), and the gateway's pending JSON + SSE notice include both (`state.rs` `ApprovalNotice`). Still missing: a decision token, and an "always allow" decision to amortize repeated asks. |
| Sandbox enforcement | landed (parity-c), unconfined default | `[sandbox] mode = "bwrap"` runs commands under bubblewrap with the network namespace unshared unless `[sandbox] share_net`; the binary is probed at boot and an absent one refuses loudly. The DEFAULT stays `unconfined` with `enforced: false` reported honestly (M1 boundary 1); D6 tracks the follow-on hardening. |
| Secret redaction in transcripts | landed (parity-c), f2a-widened | A pattern-based heuristic captures secret-shaped `export KEY=value` literals per session and masks the values in ledgered summaries and tool output (`crates/plugins/prax-builtin-tools/src/redact.rs`) — stated as a heuristic, not a guarantee: unusual key names or non-CLI secrets can still leak. The name markers cover the common credential spellings (`token`, `key`, `secret`, `password`, `credential`, `pass`, `passwd`, `auth`, `cert`, `private`, `pwd`, `cookie`, `bearer`, `signature`), matched only where the marker is not followed by another ASCII letter — compounds pass through (`GIT_AUTHOR_NAME`, `PRAX_DEPLOY_PATH`) while `PRAX_DEPLOY_PASS` (which used to leak verbatim), `MY_AUTH`, `CLIENT_CERT`, and `SSH_PRIVATE_KEY` are masked. Transformed secrets (base64/hex/reversed/split) stay a documented heuristic limit. |
| Headless safety posture | landed (design), f1-hardened | A one-shot turn boots permissive (machine, no human gate); pairing the gateway with permissive is refused at boot AND on the live `POST /v1/mode` route. An untrusted workspace is restricted in every boot shape, the restriction holds against mode switching, and the TUI offers no switch at all until `/trust`. Nothing the workspace controls reaches the model's prompt while untrusted: the workspace-instructions block and the skill catalogue are injected only when the boot's trust fact (re-read per step) says trusted, and `skill/*` refuses with the trust reason. |

## Core loop and headless

| Feature | prax status | Notes |
|---|---|---|
| Durable react loop (turns, steps, budget) | landed | `prax-durable-react-agent-loop`; the step budget ends the turn with honest `hit_step_limit` reporting (`turn.rs`). |
| Crash recovery | landed (parity-b) | `TurnDriver::resume` recovers a stranded open turn — in-process self-heal on the gateway submit path, and the `--continue`/`--resume` reopen path. |
| Subagents (task tool) | landed (parity-c) | Task/workflow tools bounded by the shipped policy gate (the boot hands the orchestration mount the same live policy the executor gates with — a policy Deny on `tool-subagent/task` refuses the delegation with that reason); children dispatch through the bounded-parallel executor (`crates/plugins/prax-tools/src/executor.rs`), so two task calls in one assistant message no longer serialize; workflow waves run branches in parallel. |
| Per-subagent model choice | landed (parity-c) | `ChildTurnRequest.route: Option<ModelRoute>` — the delegator names the child's route; `None` keeps the runner's own (`crates/prax-contract/src/orchestration.rs`). One route table entry still (`routes.rs`). |
| Per-subagent tool restrictions | landed (parity-c) | `ChildTurnRequest.allowed_tools: Option<Vec<String>>` filters the child's tool snapshot; `None` keeps the full set. All-or-nothing ceiling on the delegation itself remains. |
| Managed background tasks (`run_in_background`) | landed (parity-c) | `builtin/run` accepts `run_in_background` — the call returns a task id immediately and `builtin/task_output` polls or fetches the output (`run.rs`, `task_output.rs`). Every posture that can start a task keeps the task door reachable (fix round 5: `builtin/task_output` was default-denied in serve/accept-edits/plan, so a human-approved task could never be polled or killed; the restricted posture still denies). Every kill path (task kill, timeout, cancel, registry drop) reaps the whole descendant tree by session: the wrapper leads its own session, so every descendant that never calls `setsid` is attributed by session wherever it is reparented (`set -m` jobs, `nohup`, `disown`, double-forked daemons), prax's adopted foreign-session orphans are caught by the adoption rule, every signal is re-verified against the target's `/proc` start time (a recycled pid receives nothing), and everything killed is reaped rather than left a zombie. The registry drop sweeps every recorded task session, finished tasks included (`crates/plugins/prax-shell/src/terminal.rs` `kill_recorded_leaders`). |
| TODO tracking (TodoWrite-style) | landed (parity-c) | `builtin/todo` maintains the session task list; a `todo` session event carries it to the TUI status line (`todo done/total`) (`todo.rs`, `app.rs`). |
| Retry on provider errors | partial | Rate-limit, quota, and timeout are retried (`BackoffPolicy`); other model failures end the turn fatal. 5xx / transport-close coverage is a later wave. |
| Headless/CI surface (`-p`, JSON output, stdin) | landed (parity-b), stdin missing | `-p/--print` runs a one-shot turn whose stdout carries only the result; `--output-format json` emits one JSON object over the settled report — `{final_text, steps, turn, usage}` (`crates/prax/src/print.rs`) — with boot narration on stderr; `--turn --output-format json` renders through the same printer path now too (fix round 5: the flag used to be silently ignored on `--turn`), while plain-text `--turn` keeps its human-facing stdout narration. Still: no stdin, and the 300 s cap. |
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
