# 0012. The system prompt and project instruction files

- Status: accepted by the owner on 2026-12-01: the five rules, and the reading order of
  `deepseek-harness` for the files ("đồng ý và chốt theo kiểu thứ tự đọc file của DSH").
  Nothing in it has been run.
- Date: 2026-12-01
- Decided by: the owner

## Context

v1 (the revert branch): `prax-system-prompt` assembled the system prompt as a pure function of
who is asking (principal, workspace, agent), of extra instructions, of the summaries of the
available skills and of a frozen snapshot of the tools. The output was ordered text sections,
byte-identical for the same inputs, with a digest, "so a step's prompt is reproducible from its
log". Tool names and one-line descriptions stood in the prompt; the full schemas went in the
model request. The workspace instructions were one file, `WORKSPACE_INSTRUCTIONS.md`, read once
per driver, cut to 8 KiB and put into the system prompt. A file that could not be read became a
visible note and never failed a turn.

`deepseek-harness` at `39163dd`, read on 2026-12-01 in the READMEs of `core/system-prompt`,
`context` and `context/agent-instructions`:
- `dsh-system-prompt` is a registry and an assembly: sections with an order, variables, and the
  tool schemas. Plugins register sections. A section registered for one agent shadows a global
  section of the same name. A `system-prompt/assemble` waterfall runs per step: "The agent loop
  calls `assemble(context)` once per proposed step". An unknown variable fails the assembly,
  because "a malformed prompt is worse than a loud failure".
- Instruction files are not in the system prompt. `dsh-agent-instructions` loads "the user-global
  chain — `$DSH_HOME/AGENTS.md`, then `<agentsHome>/AGENTS.md` — followed by the project chain:
  every existing candidate file from the project root down to the session working directory, in
  broad-to-specific order". The project root is marked by `.git`. The base candidates are
  `AGENTS.md` and `CLAUDE.md`; `AGENTS.local.md` and `CLAUDE.local.md` are local overlays. Two
  files with the same content are rendered once. Each chain has a byte budget, 65,536 by
  default.
- "Workspace instructions are durable conversation content, owned per agent and per session.
  Baseline and refresh messages are ordinary sourced `user/message` events, so they replay,
  compact, and resume exactly like other history, and model-visible state is always
  reconstructable from the session log."
- It does not watch files. After a successful read, write or edit that reaches a deeper
  directory, "the next request includes the newly applicable instruction file; a changed file
  replaces its content, and a file that disappears or duplicates an earlier candidate produces
  a removal notice."
- Its changing facts are kept out of the system prompt so that the prompt stays the same from
  one process to the next.

## Decision

1. **The agent assembles the system prompt before every model request, and any plugin may add
   a section.** The assembly is a cordis waterfall that starts from the sections of the agent. A
   plugin that wants the model to know something, such as a skill or a hint about its own tools,
   adds a section there and never edits the agent (ADR 0001, point 1.3).
2. **Project instruction files are conversation, not system prompt.** Their content enters as
   records: once at the first request of a session, and again when a file changes or when the
   agent starts working in a deeper directory. So they are in the log (ADR 0009), a resumed
   session keeps them, and the system prompt stays the same between sessions.
3. **Which files, and in which order.** The chain of `deepseek-harness`, the owner's choice on
   2026-12-01. The user's global file first. Then every file from the project root, marked by
   `.git`, down to the working directory, broad to specific. The names `AGENTS.md` and
   `CLAUDE.md`, with `AGENTS.local.md` and `CLAUDE.local.md` as local overlays. v1's single
   `WORKSPACE_INSTRUCTIONS.md` is dropped.
4. **A tool is not repeated in the prompt.** The model gets the schemas in the `tools` field of
   the request. The prompt holds at most a name and one line per tool. (v1.)
5. **Two rules of failure.** An instruction file that cannot be read is reported in the
   conversation and never fails a turn (v1). A system prompt that cannot be assembled fails
   before anything is sent to the model (`deepseek-harness`).

This lives in `plugins/agent`, as a second plugin beside the loop. It reads files and listens
to tool results, so it is not a pure module (ADR 0001, point 1.4).

## Details for the sprint

- The text of the agent's own sections.
- The byte budget of an instruction chain (`deepseek-harness` 65,536; v1 8,192).
- How an injected record is worded, and how a change to a file is noticed.
- What a subagent gets. With ADR 0016.

## Not built

- Nothing.
