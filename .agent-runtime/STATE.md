# Prax v2 — state

Updated 2026-12-02. Branch `dev/v2` (= `main` @`5700432`). Old code is reference only:
`dev/v1` @`40703c2` and `revert/autonomous-hardening` @`44f35b0`; read it with
`git show <branch>:<path>`. The gateway of v1 is at `crates/plugins/prax-frontend-gateway` on
the revert branch.

## Rule of engagement

Code starts only when the owner says "vào sprint code". Until then, no scaffolding: no
`Cargo.toml`, no crate, no example.

What the owner decides, by the owner on 2026-12-01: "nhiều cái chi tiết quá tôi ko thể chốt chi
tiết được, tôi quan tâm đến những cái architect và quy luật, cách giao tiếp module như nãy giờ
hơn". So an issue goes to the owner when it is architecture, a rule, or the way two modules
communicate. A detail (a message shape, a code, a timeout, a file name, a default number) is
set by the agent, marked as its default in the ADR, and designed in the sprint that meets it.

One issue per message. No experiment apart from the build (the owner, 2026-12-01: "Ko thí
nghiệm").

## Progress

Eighteen ADRs, each settled with the owner, one issue per message. None of it has been run.

| ADR | Subject | State |
|---|---|---|
| 0001 | cordis-rs is the foundation | Accepted 2026-12-01, eight points. Amended three times: the door of an operation is said on its definition (0013); the plan is a plugin tree in the configuration (0013); the gateway never looks an agent up (0010) |
| 0002 | No tool selector | Accepted |
| 0003 | Tools follow the ACI paper | Accepted. Its two questions of architecture are answered by 0010; the rest are details for the tools sprint |
| 0004 | Every UI only through the gateway | Settled for now, 2026-12-01. Parts 3, 4, 5 and 7 to 12 of the protocol are designed in the sprint that implements them |
| 0005 | Repository layout and scope | Accepted 2026-12-01. The crate `automation` was named `orchestration` on 2026-12-02. Rules 5 and 6 are the agent's defaults |
| 0006 | Pure-Rust tools, shell, sandbox | Accepted 2026-12-01. The Linux sandbox is built first |
| 0007 | One tool registry | Accepted. The registry is the `tool/call` event of cordis (0010) |
| 0008 | Code shape | Accepted. No line-count limits |
| 0009 | Sessions as an append-only JSONL log | The shape is the owner's, 2026-12-01. What a record is: the agent's default. The rest are details for the sprint |
| 0010 | The journey of one turn | Accepted 2026-12-01 |
| 0011 | Permission | Accepted 2026-12-01. An MCP tool asks in `default` (2026-12-02) |
| 0012 | The system prompt and project instruction files | Accepted 2026-12-01 |
| 0013 | CLI and configuration | Accepted 2026-12-01, after the owner's objection to a rule of the agent |
| 0014 | The TUI | Accepted 2026-12-01 |
| 0015 | The gateway token | Accepted 2026-12-02, with rule 8 on the same day |
| 0016 | Skills | Accepted 2026-12-02 |
| 0017 | Subagents and workflows | Accepted 2026-12-02 |
| 0018 | MCP configuration | Accepted 2026-12-02 |

Milestone 1 below: approved by the owner on 2026-12-01.

Built: nothing. No code, no experiment. Nothing recorded in any ADR has been run yet.

## Still open

Nothing is left at the architecture level.

### Details, each designed in the sprint that meets it

- 0003 tools: command names and arguments, edit grammar, `run` and background runs, what "keep 5
  observations" counts.
- 0004: parts 3, 4, 5 and 7 to 12 of the protocol: trust and the token checks, connection
  generation and retries, streams on SSE, forwarded events, the three stream kinds, the session
  journal, content and binary, the list of prax's methods.
- 0006 shell: which shell per platform, whether cwd and env persist between runs, how a tool's
  child process is tied to the scope of the agent.
- 0009: the list of tags, the root, the one-writer lease on Windows, compression, resume.
- 0011, 0012, 0013, 0014, 0015, 0016, 0017, 0018: each has a section "Details for the sprint".

### Later, each on the owner's word

- The TUI at the level of Claude Code (0014): its own milestone, right after milestone 1.
- The other permission modes and the trust store (0011).
- The macOS and Windows backends, with their sandbox backends (0006).
- Skills, subagents, workflows, MCP (0016, 0017, 0018).
- A deployment behind a reverse proxy, then a web UI (0004).
- A plugin for OIDC, to authenticate through Zitadel or Keycloak (0015). It brings access for
  several users with it (0004, part 11).
- What each ADR lists under "Not now": background children, resources of an MCP server, a
  third source of skills, and the rest.

### Working assumptions, put to the owner and not objected to

- LLM protocol: OpenAI-compatible streaming endpoints, as in v1 (GLM / z.ai by default).
- Configuration and data locations keep the v1 names.
- Package names keep the `prax-` prefix (`prax-agent`, `prax-tools-aci`, `prax-tui`, …).
- Comments and docs are in English.
- Commits are made only when the owner asks. The ADRs and this file were committed on
  2026-12-02, at the owner's request ("tiến hành commit toàn bộ .agent-runtime").

## Open

Mechanisms that are built for the first time in milestone 1, with the check that shows a
failure and the way back:

| Mechanism | Where | Shown by | Way back |
|---|---|---|---|
| The table built at link time | 0004 | Check 8 | A list written by hand, one line per module of `contract` |
| The Linux sandbox in process | 0006 | Check 9 | The owner decides: no sandbox on that kernel, or a helper program |
| The permission check as an Around listener that may not call `Next` | 0010 | Check 5 | The agent asks permission through a service before it dispatches the call. The tools do not change |
| A running agent started at run time in a scope, and how a tool learns which agent dispatched a call | 0001 point 1.7, 0010 | Checks 5 and 6 | For the second: the call carries the session of the agent in its arguments. The first has no way back: it goes back to the owner |

Also open:

- Verifying macOS and Windows: no such machine here. Candidate: a GitHub Actions matrix.
- Orphan tracking on macOS; process-tree ownership on Windows, where the Job Object is the
  candidate (0006).
- The sandbox on a Windows machine, which reports `partial` by design (0006).
- Measuring the ACI defaults on the real model (0003).

## Next: milestone 1 (approved by the owner on 2026-12-01)

One turn from the TUI through the gateway, on Linux, with a real model, and every command the
agent runs under the Linux sandbox. Code starts when the owner says "vào sprint code".

Scope: `core/prax`, `core/contract`, `plugins/runtime` (sessions, llm, permission, sandbox with
its Linux backend), `plugins/tools/aci`, `plugins/tools/shell` (Linux backend only),
`plugins/agent` (the loop, the instruction files), `plugins/gateway/{protocol,client,server}`,
`clients/tui`. Permission has the modes `default` and `permissive` (0011). Skills, MCP,
orchestration and the TUI beyond the first slice are not in it.

Order inside the sprint:

- **The Linux sandbox first**, with check 9 as its proof.
- **The link-time table** (0004), with check 8 as its proof.
- Then the rest, bottom up: boot through the loader; `contract` with the operations of 0010;
  sessions; the loop; llm; the tools; permission; the gateway; the TUI; `-p`.

This sprint also designs the parts of 0004 that it meets: trust and the token checks, connection
generation and retries, streams on SSE, forwarded events, the session journal, and the list of
methods.

Checks, each pass or fail:

1. Boot goes through cordis: one test in `core/prax` loads the real plan, sees every plugin's
   `FiberHandle` become Active, and sees teardown run in reverse start order.
2. UI isolation: `cargo tree -p prax-tui` lists no `prax-*` crate other than `prax-contract`,
   `prax-gateway-protocol` and `prax-gateway-client`. Cordis may appear, through `contract`.
3. Every rule of 0003 has a unit test: in `plugins/tools/aci` (window and its position marker,
   search cap with the refusal, ambiguous edit refused, an edit that introduces a Rust syntax
   error is reverted with error + proposed text + original text, an edit that keeps old errors
   applies, explicit no-checker note) and in `plugins/tools/shell` (timeout, truncated output,
   explicit "no output").
4. The loop collapses observations older than the last 5 (unit test on the history processor).
5. End to end without a model: `test/user-simulation` plays the user at the gateway against the
   real stack and a scripted model, for two use cases (a plain answer; a tool-using turn with
   one approval). The TUI is not in that path; it is tested headless with a fake gateway, and
   once on scripted keys against a real instance (0014).
6. End to end with the real model: `prax --tui` completes a turn that views and edits a file;
   `prax --tui --continue` in a second process shows that turn and completes another. Recorded
   in `.agent-runtime/exp/`.
7. Gate: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` are
   all clean.
8. The table built at link time holds the operations marked `ui`: one test finds the entries
   for every operation milestone 1 needs, and no plugin calls any registration function.
9. The Linux sandbox: a command under `workspace-write` writes inside the workspace, is refused
   outside it, and cannot open a network socket; a grandchild process is under the same rules;
   under `danger-full-access` all three work.
10. The token: a request without one, or with a wrong one, is refused before anything else is
    read; and a command run by the agent finds neither the gateway token nor the model key in
    its environment (0015).

Later milestones, in order: the TUI at the level of Claude Code (0014); the other permission
modes and the trust store; the macOS and Windows backends, with their sandbox backends; skills,
subagents, workflows; MCP; thicker user-simulation and scenarios; ACI default measurement.
After those, when asked for: a reverse proxy deployment with a web UI, then a plugin for OIDC.
