# prax-agent-registry

Agent identity and idempotent command admission: mints agents, gives each
one a canonical session (through `prax-session`), and admits commands
exactly once per `(principal, agent, command_id)`.

## Guarantees

- **Exactly-once admission** — replays (reconnects, client retries) return
  `Duplicate` and queue nothing.
- **Sessions come from the session store** — every agent log follows the
  same batch-atomic rules; the registry never writes logs itself.
- **Fail-closed wiring** — the plugin refuses to boot without the session
  service (spawn `session` first).

## Check it yourself

```sh
cargo test -p prax-agent-registry
cargo clippy -p prax-agent-registry --all-targets -- -D warnings
```
