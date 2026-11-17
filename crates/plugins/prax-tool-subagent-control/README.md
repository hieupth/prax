# prax-tool-subagent-control

Control tools: `subagent.list` reads statuses from the durable ledger; owner checks deny wrong owners without existence confirmation.

## Check it yourself

```sh
cargo test -p prax-tool-subagent-control
cargo clippy -p prax-tool-subagent-control --all-targets -- -D warnings
```
