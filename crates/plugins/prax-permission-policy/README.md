# prax-permission-policy

Allow / ask / deny for every tool call, decided **before** dispatch and
re-checked **at** dispatch. Default is deny; children never get more than
their parent.

## Guarantees

- **First match wins** over an ordered rule list (`"ns/name"`, `"ns/*"`,
  `"*"` targets); no match falls to the default effect (deny in every
  shipped preset).
- **Delegation is a gated tool call** — starting a subagent is the
  `tool-subagent/task` call, admitted only where this policy admits it,
  so delegation can never unlock anything.
- **Dispatch-time revalidation** — `seal`/`still_current` fingerprints the
  policy revision; a policy swap between check and dispatch is caught.

## Presets

`Policy::read_only()`, `Policy::workspace_write()` (bash asks),
`Policy::danger_full_access()` (explicit operator opt-in).

## Check it yourself

```sh
cargo test -p prax-permission-policy
cargo clippy -p prax-permission-policy --all-targets -- -D warnings
```
