# prax-approval

Human approval of exact-effect operations, audited into the session log.

## Guarantees

- **Durable before visible** — the request commits (fsynced via the
  session backend) before any approver can be asked.
- **Exactly one decision** — racing deciders produce one terminal
  decision and one `AlreadyDecided`; no second allow.
- **Expiry is deny** — an unanswered request past its expiry decides
  deny, even for a late allow.
- **Recheck at dispatch** — the decision must match the exact operation
  hash and the clock right before the effect runs.

## Check it yourself

```sh
cargo test -p prax-approval
cargo clippy -p prax-approval --all-targets -- -D warnings
```
