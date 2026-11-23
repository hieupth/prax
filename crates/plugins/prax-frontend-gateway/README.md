# prax-server-gateway

The authenticated face of a running prax: HTTP + SSE for every
frontend (the TUI first).

## Guarantees (each pinned by an HTTP test)

- **Admission is idempotent** — a message carries the client's
  `command_id`; replays return `duplicate` and start nothing
- **events.follow is gap-free** — committed events replay after the
  cursor, then the live feed attaches; consumers dedup by `seq`
- **Approvals round-trip** — a bash `ask` surfaces as a pending approval
  (SSE + bridge); a human answers once via `POST /respond`; double
  answers are idempotent no-ops; timeout is deny
- Auth: a static bearer token the composition root hands in as data
  (`None` disables auth — tests and loopback; the `prax` CLI reads it
  from `PRAX_GATEWAY_TOKEN` / `prax.toml`); binds loopback by default

A successful HTTP response acknowledges **admission**, never completion
— the durable events are the truth.

## API

```
POST /v1/sessions                     -> { session_id }
POST /v1/agents                       -> { agent_id }
POST /v1/agents/{id}/messages         -> { admitted, duplicate }
GET  /v1/agents/{id}/status           -> { busy }
GET  /v1/sessions/{id}/events?after=N -> SSE (gap-free, dedup by seq)
GET  /v1/approvals                    -> SSE (approval notices)
POST /v1/approvals/{id}/respond       -> { delivered }
```

## Check it yourself

```sh
cargo test -p prax-server-gateway
cargo clippy -p prax-server-gateway --all-targets -- -D warnings
```
