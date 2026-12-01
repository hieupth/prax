# 0013. CLI and configuration

- Status: accepted by the owner on 2026-12-01, with rules 3 and 4 rewritten after the owner's
  objection ("đồng ý chốt"). Nothing in it has been run.
- Date: 2026-12-01
- Decided by: the owner

## Context

v1 (the revert branch, `crates/prax`): one binary with these surfaces: `prax` (the full stack
and the gateway on a fixed port), `prax --tui` (the gateway on an ephemeral loopback port, with
a token minted when none is configured, `--continue` or `--resume ID` to reopen a session),
`prax --turn "..."` (one turn with a narration), `prax -p "..."` (one turn, the result only),
and `prax --headless`. The configuration came from `prax.toml` and from environment variables
(`PRAX_LLM_*`, `PRAX_PORT`, `PRAX_GATEWAY_TOKEN`, `PRAX_WORKSPACE`, `PRAX_DATA_DIR`,
`PRAX_MODE`), with "env beats file beats default". The LLM plugin read the model key itself, at
request time, from the variable named by `api_key_env`. The trust store was a file under the
config home, outside every workspace on purpose: "a file inside the tree the gate distrusts is
itself shippable by a hostile repo".

`deepseek-harness` (its `docs/cli-help.md`, read on 2026-12-01): `dsh [--profile] <name>` boots
"a DeepSeek Harness profile — an ordered stack of plugin-bundle patch [layers]". `--patch
<path>` adds an overlay, `--dump-config` prints the composed tree, `dsh plugin --profile <name>
add <package>` installs a plugin into a profile. Its profiles (`web`, `headless`, `acp`) are
user-editable plugin trees, because JavaScript can load a package at run time.

`cordis-loader` 0.6.1, read from its source on 2026-12-01: `PluginEntry` "is required in the
wire form" and derives `Serialize` and `Deserialize` with `deny_unknown_fields`. Its comment:
"Unknown fields are rejected: a misspelled declaration such as `disable` or `isolated` would
otherwise fall back to a default and change what executes." `LoadPlanBuilder::add_plugin`
validates and admits one row. So a plan read from a configuration file needs no format of
prax's own.

## Proposal

1. **Only `prax` reads the command line, the environment and the configuration file.** A plugin
   receives its configuration through the load plan (ADR 0001, points 1.2 and 1.5) and reads
   nothing else by itself. In v1 the LLM plugin read the model key from the environment at
   request time; now `prax` reads it and hands it over in the plan.
2. **Three sources, and a later one wins:** the defaults in code, the configuration file, the
   environment variables, the command-line flags. A flag is one more source for the
   configuration of one plugin: `--dangerously-skip-permissions` for permission (ADR 0011),
   `--sandbox <mode>` for the sandbox (ADR 0006).
3. **The plan is a plugin tree in the configuration, as in `deepseek-harness`.** The owner
   objected to an earlier rule of the agent that kept the list of plugins in code: "tôi thấy DSH
   có cây plugin có lợi thế đó chứ". The owner is right. `cordis-loader` is built for it: its
   plan row, `PluginEntry`, is itself a serialized form with the fields `key`, `name`, `config`,
   `disabled`, `inject` and `isolate`, the shape of a row in the `cordis.yml` of
   `deepseek-harness`, and it rejects unknown fields. Three layers, as there: the plan shipped
   in the binary, then the user's `prax.toml`, then each `--patch <file>` overlay. The user's
   file holds only the rows that differ from the shipped plan. `prax --dump-plan` prints the
   composed tree. Several compositions are several overlays; milestone 1 needs none, because
   `--tui` and `-p` change only which program talks to the gateway (ADR 0004).
4. **A row may only name a plugin that is compiled into the binary.** The binary carries the
   catalog of keys. A row with an unknown key fails at boot and names the key. Rust has no
   stable ABI for loading compiled code at run time, so `dsh plugin add <package>` has no
   equivalent here. Extension by others comes through a process boundary: MCP servers for tools
   (ADR 0007).
5. **A wrong value fails at boot**, naming the plugin and the key. (v1 and `deepseek-harness`
   both fail loud.)
6. **A secret reaches a plugin through the plan, in memory.** It is never printed and never
   passed through the arguments of a process or the environment. (v1 kept its `--tui` token
   that way.) A secret that the operator sets as an environment variable is read by `prax`
   once, and goes no further (ADR 0015).

The names stay those of v1, as the working assumption says: `prax.toml`, `PRAX_*`, the config
and data directories under the XDG paths.

The surfaces of milestone 1: `prax`, `prax --tui`, with `--continue` or `--resume ID`,
`prax -p "<prompt>"`, `--dangerously-skip-permissions`, `--sandbox <mode>`. v1's `--turn` and
`--headless` are not carried.

## Details for the sprint

- The sections and keys of `prax.toml`, one section per plugin.
- Which directory holds sessions and logs, and how tests point `prax` at another one.
- The trust store for the milestone on permission modes, which v1 kept outside the workspace.
- What `-p` prints, and whether it keeps `--output-format json`.

## Not built

- Nothing.
