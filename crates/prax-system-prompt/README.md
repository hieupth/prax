# prax-system-prompt

Pure, reproducible system-prompt assembly.

## Guarantees

- **Pure function** — identical inputs give byte-identical output and one
  stable digest; a changed digest means something real changed.
- **Token discipline** — tools appear by name and one-line description;
  full JSON schemas ride the model request, not the prose.
- **Frozen snapshots in** — the tool snapshot is already frozen by the
  registry; the prompt derives from it deterministically.

## Check it yourself

```sh
cargo test -p prax-system-prompt
cargo clippy -p prax-system-prompt --all-targets -- -D warnings
```
