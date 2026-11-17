# prax-sandbox-linux

Honest process confinement — M1 modes. The service answers "is this
execution confined?" with a report that never overclaims, and refuses
(fail closed) any mode it cannot enforce here.

## Guarantees

- **Never overclaims** — the only M1 mode is `Unconfined` (explicit
  operator opt-in); its report says plainly that OS isolation is NOT
  enforced.
- **No silent downgrade** — requesting `WorkspaceWrite`/`ReadOnly` in M1
  returns `NotEnforceable` (mapped to `SecurityDenied`), never a quiet
  fallback to unconfined.
- **Proof when real confinement lands** — post-M1 bubblewrap sits behind
  the same `preflight` call with `enforced: true` and machine-checkable
  evidence.

## Check it yourself

```sh
cargo test -p prax-sandbox-linux
cargo clippy -p prax-sandbox-linux --all-targets -- -D warnings
```
