# prax-skill

Packaged instructions the model loads on demand — parity with Claude
Code's skill mechanism.

## How it works

- **Discovery**: `.prax/skills/*/SKILL.md` — frontmatter `name` +
  `description`, body = instructions, sibling files = resources. Broken
  skills (name mismatch, missing description, no SKILL.md, empty body)
  are skipped **with reported reasons**; one bad skill never hides the
  rest.
- **Token discipline**: the system-prompt section lists names +
  descriptions only; bodies load through the `skill` tool exactly when
  the model asks.
- **Instructions, never code**: loading a skill executes nothing — it
  returns text and resources into the conversation.

## Guarantees (each pinned by a test)

- Discovery finds skills and their resources; prompt section never
  contains instruction bodies
- Broken skills report and are skipped; the good ones survive
- No skills is a valid, silent state
- Loading returns the full body plus every resource; unknown names fail
  with guidance

## Check it yourself

```sh
cargo test -p prax-skill
cargo clippy -p prax-skill --all-targets -- -D warnings
```
