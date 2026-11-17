//! prax-shell — the model's one door into a shell: the per-agent
//! persistent terminal engine and the `tool-shell/bash` tool with its
//! guard chain. One crate because the tool without its engine (and the
//! engine without its tool) is half a subsystem.
//!
//! # What this crate is
//!
//! - `terminal`: persistent per-agent bash contexts, process-group
//!   reaping, bounded output
//! - [`terminal_plugin`]: the Cordis wrapper publishing the terminal
//! - `bash`: the `tool-shell/bash` tool — permission, approval,
//!   checkpoint, dispatch, honest settlement
//! - [`bash_plugin`]: the Cordis wrapper registering the tool
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-shell
//! cargo clippy -p prax-shell --all-targets -- -D warnings
//! ```

pub mod bash;
pub mod bash_plugin;
pub mod terminal;
pub mod terminal_plugin;
