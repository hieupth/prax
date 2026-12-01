# 0002. No tool selector

- Status: accepted
- Date: 2026-12-01
- Decided by: the owner

## Context

v1 shipped `prax-tool-selector-cactus`: a per-step selector that keyword-scored tool names and
descriptions against the user's message and advertised only the scoring subset. It hid the
execution tool mid-conversation whenever its description lacked the user's words. The re-scope
branch had already removed it (`3dd065c`).

## Decision

v2 has no per-step tool selection and no selector seam anywhere (no `StepSelector`). Every
registered tool's schema is advertised on every step. The owner: "loại bỏ hoàn toàn cactus".

## Consequences

- The "tool disappeared" class of bug cannot occur.
- Tool schemas are paid on every step, so the tool list has to stay small (ADR 0003). MCP
  (ADR 0005) is where that list can grow; if it becomes a problem, the answer is brought to the
  owner, not a keyword selector.
