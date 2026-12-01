# 0017. Subagents and workflows

- Status: accepted by the owner on 2026-12-02 ("đồng ý nhưng đổi tên automation thành
  orchestration cho đúng hơn"): the ten rules, and the crate named `orchestration`. Nothing in
  it has been run.
- Date: 2026-12-02
- Decided by: the owner

## Context

ADR 0001, point 1.7 already decides that a subagent runs in a child scope of its parent. This
ADR says the rest.

v1 (the revert branch): `prax-orchestration`, "delegation and declarative workflows: the
subagent manager, child execution, the task and workflow tools, the workflow run ledger, DAG
validation, and the wave engine. One crate because they are one subsystem". There a workflow was
"a whole workflow spec (the model authors this JSON)", checked before it starts: at least one
node, no cycle, no unknown node. `prax-tool-subagent-control` let the model list, read the status
of and interrupt children, with "ownership denials" from the manager: "unknown and foreign ids
deny identically", and a status that "reads the durable ledger".

`deepseek-harness` at `39163dd`, read on 2026-12-02 (the READMEs of `packages/subagent` and
`packages/workflow`, the notes of 2026-06-21 and 2026-07-25):
- Delegation is a seam with several providers that coexist: "a fresh in-process child", "an
  in-process child seeded from the parent's completed history", "an out-of-process child over
  the Agent Client Protocol", and children that are Codex or Claude Code through their official
  protocols. The service is "a named-provider registry".
- "Each in-process subagent runs in its **own `Session`** (own id, `parentSession` lineage),
  persisted independently", and "the parent's log records only the spawn `tool/call` and its
  `tool/result` ... while child steps and tool calls remain outside the parent log."
- "Delegation could therefore widen a parent that had switched to `read-only`". So a child starts
  with the policy of its parent at the moment of the delegation, and its approval policy is
  pinned to `never`: "a confined child reports the limitation instead of retrying". "Snapshot at
  delegation is the semantic ... a running child does not follow later parent switches."
- A workflow there "lets an agent run orchestration scripts that delegate work to subagents and
  return a final value": a script the model writes, run in a sandboxed runtime. Claude Code does
  the same.

## Decision

### Subagents

1. **A subagent is another running agent with its own session.** It starts when its parent
   delegates a task through a tool, and later when the user asks for one from the UI. It runs in
   a child scope of its parent (ADR 0001, point 1.7): disposing the parent disposes it, and
   cancelling the parent cancels it.
2. **Its own log, linked to the log of its parent.** The child has its own session and its own
   JSONL file, and its header names its parent. The log of the parent holds only the tool call
   that started the child and the final result of the child. The steps and the tool calls of the
   child stay in the child's log. This follows from ADR 0009: what a model sees is derived from
   its own log, and a child has a context of its own.
3. **One door to start a child, and one kind of child.** The agent plugin starts any running
   agent, a child included: an operation of `contract` that starts one in a given scope, for a
   given session, with a first prompt. The orchestration plugin owns delegation: the tool the model
   calls and the session of the child. The only kind of child is a new prax agent in the same
   process. The owner on 2026-12-02: "hiện tại ko có loại nào khác ngoài prax". An earlier draft
   of this rule spoke of several kinds, each a provider, as `deepseek-harness` has: a child
   seeded from the history of its parent, a child in another process, a child that is Codex or
   Claude Code. None of that is built or designed.
4. **A child never widens its parent.** It starts with the permission mode and the sandbox mode
   of its parent at the moment of the delegation, and never with a looser one. It does not ask
   the user: a question with nobody to answer it is refused (ADR 0011, rule 4), so a blocked
   child reports the limitation instead of retrying. A later change in the parent does not reach
   a child that is running.
5. **In the foreground first.** The parent waits for the result. A child in the background, where
   the parent goes on and is told when the child finishes, comes after.
6. **A parent may list and interrupt its own children, and only its own.** An unknown or foreign
   id is refused in the same way. What was started and how it ended is in the log, so a restarted
   process answers from the log. (v1.)
7. **What a child gets.** The system prompt, the instruction files, the skills and the tools of
   its parent. The depth is bounded. A file that defines a named kind of subagent comes later.

### Workflows

8. **A workflow is a plan written as data, not as code.** The model writes a graph: nodes, each
   a task for a subagent, and edges that say which node needs which. prax checks it before
   anything runs: at least one node, no cycle, no unknown node. It runs it in waves, with a bound
   on how many children run at once, and it records the run in the log. (v1.) This is the one
   choice in this ADR. `deepseek-harness` and Claude Code run a script that the model writes, in
   a runtime for scripts. prax has none under its rule of no helper program (ADR 0006), and
   embedding an interpreter is a second language to keep safe. The graph is the form here.
9. **A workflow uses the same door as one subagent.** Every node starts a child through the
   operation of rule 3, under the inheritance of rule 4. The engine of workflows adds no path of
   its own to a permission or to the sandbox.
10. **Where it lives.** In `plugins/orchestration`: one crate with two plugins, delegation and
    workflows, as in v1, because they are one subsystem. The owner asked on 2026-12-02 whether
    the split is reasonable ("tôi ko biết chia như vậy có hợp lý hay ko"). The agent's advice:
    it is, for three reasons. The two crates answer two different questions: the agent crate is
    what one agent does and how agents are started, and the orchestration crate is what several
    agents do together. Delegation and workflows are plugins an instance can turn off, and they
    grow: the orchestration of v1 had nine modules. And between the two crates there is exactly
    one operation, with which orchestration asks the agent plugin to start a running agent in a
    scope, beside the records of the sessions that every plugin can hear. No import and no
    trait. The split would be wrong if more operations had to pass between the two; they would
    then merge. Keeping everything in the agent crate and splitting later is also sound under
    ADR 0005, rule 4, and is the alternative. The owner agreed and renamed the crate: "đổi tên
    automation thành orchestration cho đúng hơn". It was `automation` in the first tree and in
    v1 it was `prax-orchestration`. ADR 0005 carries the new name.

## Not now

Each arrives on the owner's word, with a line here: a child in the background; a child that can
be given more work after it finishes; messages between agents that are not parent and child; a
file that defines a named kind of subagent; another kind of child, such as one seeded from the
history of its parent or one in another process.

## Details for the sprint

- The bound on depth, and on how many children run at once.
- The shape of the graph the model writes, and what a node may carry.
- What the parent is told while a child runs.
- How the UI shows a child session.

## Not read, not built

- Not read in `deepseek-harness`: the READMEs of the providers and of the control tool, its
  note on dynamic workflows, and its `team` packages.
- Not built: anything.
