# prax-skill

Packaged instructions the model loads on demand — parity with Claude
Code's skill mechanism.

## How it works

- **Discovery**: `.prax/skills/*/SKILL.md` in the workspace **and**
  `$HOME/.prax/skills` (workspace wins a name clash) — frontmatter
  `name` + `description` + optional `allowed-tools` (surfaced to the
  model, not enforced here), body = instructions, sibling files =
  resources. Broken skills (name mismatch, missing description, no
  SKILL.md, empty body) are skipped **with reported reasons**; one bad
  skill never hides the rest.
- **Token discipline**: the system-prompt section lists names +
  descriptions only. The `skill` tool returns instructions plus a
  resource **listing** (name + size); a follow-up call passing
  `resources: [...]` loads those bodies — each piece exactly when the
  model asks.
- **Instructions, never code**: loading a skill executes nothing — it
  returns text into the conversation.

## Guarantees (each pinned by a test)

- Discovery finds skills in both layers and their resources; prompt
  section never contains instruction bodies
- Broken skills report and are skipped; the good ones survive
- No skills is a valid, silent state
- Invocation lists resources (name + size, vanished ones marked
  unavailable); the follow-up loads requested bodies; unknown skills,
  unknown resources, and unreadable files all fail or report with
  guidance
- A workspace skill shadows a same-named user skill

## Check it yourself

```sh
cargo test -p prax-skill
cargo clippy -p prax-skill --all-targets -- -D warnings
```
