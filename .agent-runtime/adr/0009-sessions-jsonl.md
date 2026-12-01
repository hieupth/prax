# 0009. Sessions: an append-only JSONL log

- Status: draft — the owner decided the shape on 2026-12-01; the details are open
- Date: 2026-12-01
- Decided by: the owner

## Decision so far

A session is stored data, not a running thing (ADR 0001, point 1.7). It is stored as JSONL in
the style of `deepseek-harness`. The owner: "sessions thì lưu JSONL bắt chước theo kiểu của
deepseek-harness".

## What that style is

Read from `~/Projects/deepseek-harness` at `39163dd` (2026-11-13), from its notes
`.agents/notes/archived/architecture/2026-06-14-session-persistence.md` and
`2026-07-24-project-session-directories.md`, from one recorded session under
`apps/cli/tests/profiles/headless/tests/expected/`, and from the file list of
`packages/session/session-persistence-jsonl`.

- One append-only file per session. The first line is a header: format version, session id,
  creation time, working directory. The format is on version 4.
- Every later line is one record: `{"type": "<tag>", "data": {...}}`.
- The log is the single source of truth. What the model sees of the history is derived from it.
- Flushed records are never rewritten. A crashed turn is closed, never truncated.
- Files live under a configured root, grouped by project directory, one directory per session:
  `<root>/--<normalized-cwd>--/<session-id>/session.jsonl`.
- Later additions in deepseek-harness: zstandard compression, bounded write batching, a catalog
  migration, a Windows path for durable publishing.

v1 already ported this intent to Rust in `prax-sessions/src/jsonl.rs`: one file per session, a
lock file held with `flock`, batch-atomic appends, recovery of a torn last line.

## Open

- Which records prax writes: the list of tags.
- Where the root is, and whether prax groups by project directory as deepseek-harness does.
- Holding one writer at a time on Windows: v1 used `flock`, which is Unix only (ADR 0006).
- Whether prax compresses.
- Answered on 2026-12-01 by ADR 0010 and ADR 0003. The log stores every record the agent
  announces. The collapsing of old observations (ADR 0003, item 7) is not a matter of storage:
  the agent does it when it builds the model context from the records.
- **What a record is.** The agent's default, put to the owner on 2026-12-01 and not objected
  to: a record is a
  fact needed later, and it is stored. The user's message, the assistant's message, a tool call,
  its result, a permission question and its answer, the end of a turn, the usage. A progress
  event is not stored: a token chunk, the output of a command that is still running. It reaches
  the UIs live and is gone after a reconnect, when the UI reads the complete message from the
  log. So the log stays small, and the model context is built from complete records.
  `deepseek-harness` puts its token chunks on the stream as session events too; how it stores
  them was not read.
