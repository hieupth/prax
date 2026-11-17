# prax-durable-react-agent-loop

The agent brain: one turn from a user message to a settled answer,
durable across crashes. This is where the **run-keeper** lives.

## How a turn runs

```
admit user message → turn/start →
  step: freeze tool snapshot → assemble prompt (history = committed
  projection only) → model attempt →
    tool_calls → assistant/message + tool/call… → executor batch →
      tool/result… → step/end → next step
    stop → assistant/message + step/end + turn/end
```

Every transition is a session event **before** the next thing happens —
a crash leaves a log whose brackets say exactly where to resume.

## Guarantees (each pinned by a test)

- **First end-to-end chat**: scripted model + real bash through the whole
  stack; the log reads `user/message → turn/start → step/start →
  assistant/message → tool/call → … → tool/result (real terminal output)
  → turn/end`, history comes only from the committed projection
- **Run-keeper**: 429s wait (backoff, honoring `Retry-After`) and retry
  the same step until success; the budget running out surfaces the last
  failure; `Unauthorized` (401) is fatal immediately, never retried
- **Resume**: a crash-shaped open turn (`turn/start`, `step/start`,
  dangling) is closed deterministically and finishes with the correct
  final answer — brackets repaired, `turn/end` present

The model is a `ModelClient` seam: production streams through the LLM
provider; tests script it (no network).

## Check it yourself

```sh
cargo test -p prax-durable-react-agent-loop
cargo clippy -p prax-durable-react-agent-loop --all-targets -- -D warnings
```
