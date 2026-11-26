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
- **Proof when the operator selects `bwrap`** — the bubblewrap engine
  (`[sandbox] mode = "bwrap"` in the boot's sandbox config) runs every
  command inside a bubblewrap namespace (filesystem read-only except
  the workspace and data dir, a fresh minimal `/dev` — never the
  host's writable device tree, private `/tmp`, pid + ipc + net
  unshared unless `share_net`) and answers the same `preflight` seam
  with `enforced: true` and machine-checkable evidence. A machine
  without the bubblewrap binary refuses the mode — at boot and at
  every preflight — instead of confining nothing.

## Check it yourself

```sh
cargo test -p prax-sandbox-linux
cargo clippy -p prax-sandbox-linux --all-targets -- -D warnings
```
