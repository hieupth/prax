# 0016. Skills

- Status: accepted by the owner on 2026-12-02 ("đồng ý"), all eight rules. Nothing in it has
  been run.
- Date: 2026-12-02
- Decided by: the owner

## Context

v1 (the revert branch, `crates/plugins/prax-skill`): "packaged instructions the model loads on
demand". It scanned "the workspace `.prax/skills/*/SKILL.md` **and** the user-level
`$HOME/.prax/skills` (frontmatter `name` + `description` + optional `allowed-tools`, body =
instructions, sibling files = resources; the workspace wins a name clash), lists the catalogue in
the system prompt by **name and description only** (token discipline — bodies never load
wholesale), and registers one `skill` tool. Calling the tool with a name returns that skill's
instructions plus a **listing** of its resources (name + size); a follow-up call passing
`resources: [name...]` loads those file bodies". "A skill is **instructions plus files, never
code**: nothing executes on load. Broken skills (bad frontmatter, empty body) are skipped with a
reported reason; one bad skill never hides the rest." The catalogue was "rescanned per snapshot;
a broken or new skill only affects the NEXT step, never an in-flight one".

`deepseek-harness` at `39163dd` (the READMEs of `packages/skill` and `packages/skill/skill`,
read on 2026-12-02): a registry, `ctx.skills`, that "merges skill catalogs from any provider and
resolves the winning skill for a name"; a filesystem provider that "discovers skills from
project, custom, and user directories and watches them for changes"; bundled skills; and
`tool-skill`, which "publishes the session skill catalog and the model-facing `skill` loader
tool" and accepts "direct `/name` invocation". Each skill carries "an invocation policy" with
`modelInvocable` and `userInvocable`. The registry is layered by scope, and "the nearest layer
wins a duplicate name".

Claude Code has the same shape: a skill is a directory with a `SKILL.md`, its name and
description stand in the context, and its body is loaded when needed.

## Decision

1. **What a skill is.** A directory with a `SKILL.md`: a name, a description, and a body of
   instructions, with optional files beside it. Instructions and files, never code. Nothing runs
   when a skill loads. (v1.)
2. **Two sources.** The project, under `.prax/skills/`, and the user, under `~/.prax/skills`.
   When a name is in both, the project wins. (v1.)
3. **A skill reaches the model in two steps, so that it costs tokens only when used.**
   - The list. For each skill, its name and one line of description. It comes as one section of
     the system prompt, through the waterfall of ADR 0012.
   - The body. Through one tool, `skill`. The skills plugin registers it as any tool plugin
     does (ADR 0010): it adds the tool to the list, and answers for it when it is called. Loading
     returns the instructions and a listing of the skill's files. The model asks for a file body
     when it needs it.
4. **A loaded skill is conversation, not system prompt.** Its body comes back as the result of a
   tool call, so it is a record in the log (ADR 0010, rule 3), and a resumed session still has
   it.
5. **Rescanned before each request, with no file watcher.** A new or broken skill affects the
   next request and never one in flight. A broken skill is skipped with its reason, and one
   broken skill never hides the rest. (v1.)
6. **A skill never widens a permission and never loosens the sandbox.** It is text. Whatever
   the agent does because of a skill goes through the permission layer (ADR 0011) and the
   sandbox (ADR 0006), like anything else. A skill inside a repository is content the user did
   not write.
7. **Two flags in the frontmatter:** whether the model may load the skill, and whether the user
   may call it by name. Both are on by default. The call by name, `/name`, is a face in the TUI
   and comes with the TUI milestone (ADR 0014, group B). (`deepseek-harness`.)
8. **Where it lives.** In `plugins/agent`, as a third plugin beside the loop and the instruction
   files: it reads directories, adds a section to the prompt, and answers a tool call.

## Details for the sprint

- The fields of the frontmatter. Whether v1's `allowed-tools` is kept, which can only narrow.
- The size limit of a skill body and of a file it hands out.
- How `/name` expands in the TUI.
- What a subagent gets. With ADR 0017.

## Not read, not built

- Not read in `deepseek-harness`: the READMEs of `tool-skill` and `skill-filesystem`, and the
  note on its layered skill registry.
- Not built: anything.

## When another source of skills appears

A plugin that ships skills of its own is a second source. It then joins as the tools do, with
two operations in `contract`: one to add to the list, and one to load a name it owns. That is
the provider of `deepseek-harness` with no registry to write. It is not built before something
needs it.
