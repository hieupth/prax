# 0008. Design rules: architecture and comments

- Status: accepted — the owner agreed the three lists on 2026-12-01
- Date: 2026-12-01
- Decided by: the owner (the focus); the rules were the agent's proposal

## Context

The owner finds the old source bulky and tangled. Measured on `revert/autonomous-hardening`
(`44f35b0`), product code only, with a throwaway script, so approximate:

| Measure | Result |
|---|---|
| Files over 1,000 lines | 11; the largest is 2,409 (the shell engine) |
| Functions over 100 lines | 19; the longest is `assemble` in `prax/src/boot.rs` at 461 |
| Comment lines | 12,401, 29% of all non-blank lines |
| Traits with exactly one implementing type | 16 of 26 |
| Functions of 50 lines or fewer | 93% |

v1's gate (`rustfmt`, `clippy --all-targets -- -D warnings`, pedantic) sees lines of code inside
a function. The bulk sat one level up: long files, long comments, and a trait plus a slot for
every collaboration between plugins. The numbers are evidence of where to look, not limits: the
owner rejected line-count thresholds.

## Decision

The owner (2026-12-01): do not be rigid about line counts; what matters is the architecture
and comments that are short, concise and easy to understand.

### Architecture

1. **One module, one job.** A module owns one concern and can state it in one sentence. When
   one change always touches two modules together, they are one module or the boundary is in
   the wrong place.
2. **Dependencies point one way** (ADR 0005, rule 1): clients depend on `contract`; plugins on
   `contract` and `cordis-core`; `core/prax` on the plugins, as a boot list only. No plugin
   imports another plugin.
3. **Concrete inside, trait at the boundary.** Inside a crate, code calls concrete types. A
   trait exists only where two plugins meet, or when two implementations exist.
4. **Only something with a lifecycle is a plugin** (ADR 0001, point 1.4).
5. **No layer for a need that does not exist yet.** No seam, hook or indirection for a
   replacement nobody has asked for.
6. **`contract` stays small:** types and trait declarations only; a service enters only for a
   real plugin boundary.

### Comments

1. A comment says why, in plain words. What the code does is read from the code and its names.
2. No narrative, no history, no justification. Longer reasoning goes into an ADR or the commit
   message.
3. A public item gets a short rustdoc line saying what it is for.

### How the rules are kept

Each sprint ends with one `rust-review` by a reviewer who did not write the code, with the two
lists above added to its checklist. Findings are listed as must fix, should fix and consider;
the owner decides what is fixed. No counting script, no SOLID checker, no audit waves.

Dependency direction (architecture rule 2) is checked in that review. No gate command is
added unless the owner asks for one (the agent's default, 2026-12-01).
