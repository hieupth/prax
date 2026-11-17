# prax-compaction

`/compact` for prax: shrink what the model sees, never the truth.

## Invariants (each pinned by a test)

- **The log is never rewritten** — compaction is an event; the marker
  (`Compaction { compaction, through_seq, summary }`) appends alongside
  every other fact
- **The projection changes, the truth doesn't** — after a marker the
  model-visible surface is `[summary] + [events after the cutoff]`;
  replay reproduces the same projection deterministically
- **Safe boundary only** — compaction refuses while a ToolCall is
  awaiting its ToolResult (mid-step is never compacted)
- **Threshold + minimum** — auto-trigger when accumulated tokens cross
  the configured threshold; too-short logs refuse

## Check it yourself

```sh
cargo test -p prax-compaction
cargo clippy -p prax-compaction --all-targets -- -D warnings
```
