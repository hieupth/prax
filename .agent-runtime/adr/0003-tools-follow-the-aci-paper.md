# 0003. Tools follow the ACI paper

- Status: accepted. Items 1 to 7 are the owner's answers (2026-12-01). The two questions of
  architecture it carried are answered by ADR 0010; what remains under Open are details for the
  tools sprint.
- Date: 2026-12-01
- Decided by: the owner

## Context

The paper is *SWE-agent: Agent-Computer Interfaces Enable Automated Software Engineering*
(arXiv 2405.15793). The owner's rule: "tools phải hoàn toàn tuân theo nghiên cứu paper ACI".

Two facts about the paper shaped the reading:

- Its numbers are tied to one model. The best configuration for GPT-4 Turbo is a 100-line window
  with the last 5 observations kept; for Claude 3 Opus three configurations tie, one of them
  200 lines with full history (Table 5). The ablations ran on 300 SWE-bench Lite instances with
  GPT-4 Turbo (Table 3).
- Its setting is one agent in a Docker container, editing Python with flake8, assuming the
  original code is well-formed. prax has several agents, durable sessions, any language, and
  user code that may already contain errors.

## Decision

1. **Scope.** Tools that face the computer (view, search, edit, create, run) follow the paper's
   command design. Other tools (todo, subagent, skill, MCP) follow the four principles.
2. **Principles are law.** Actions are simple and easy to understand; compact and efficient;
   environment feedback is informative but concise; guardrails against error propagation.
3. **Numbers are defaults.** Window of 100 lines; at most 50 search results, refusing and asking
   for a narrower query beyond that; keep the last 5 observations. They are measured on the real
   model and changed only on evidence recorded in `.agent-runtime/exp/`.
4. **Stateless view and edit.** Every call names the path; there is no "open file" state as in
   the paper's `open`/`goto`/`scroll` + `edit n:m`.
5. **Edit guardrail compares before and after.** An edit is reverted only when it introduces
   errors that were not there before.
6. **The guardrail checks Rust, in process** (`syn`). For other file types the edit applies and
   the feedback states that no checker exists.
7. **Context management belongs to the agent loop.** Collapsing old observations is part of the
   ACI, not of a tool.

## Consequences

- Guardrails are testable without a model.
- The deviations from the paper are deliberate: stateless tools, before/after lint, Rust-only
  check.
- The Rust check is syntax only; undefined names are not caught.
- Not yet measured: whether the defaults fit the model prax targets.

## Open (details, designed in the tools sprint)

- Answered on 2026-12-01 with ADR 0010: how a tool call reaches its plugin, and where the
  permission check sits.
- Exact command names and arguments (paper: `search_file`/`search_dir`/`find_file`; v1:
  `search`/`find`).
- Grammar of the stateless edit. Default: v1's unique old-to-new text replacement that refuses
  ambiguous matches.
