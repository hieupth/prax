//! prax-shell — the terminal engine: per-agent persistent bash contexts
//! behind the contract `terminal-executor` seam.
//!
//! # What this crate is
//!
//! The engine only: persistent per-agent bash state (cwd and exports
//! survive across commands), process-group reaping on timeout, bounded
//! output. [`terminal_plugin`] publishes it both as the concrete
//! `prax/terminal` service and as the contract
//! `prax/terminal-executor` seam — command tools (`builtin/run`)
//! resolve the seam and never name this crate, so a sandbox or PTY
//! engine can replace this one without touching a consumer.
//!
//! The bash TOOL that used to live here moved to `prax-builtin-tools`
//! (`builtin/run`) — the engine stays swappable precisely because the
//! tool does not live in its pocket.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-shell
//! cargo clippy -p prax-shell --all-targets -- -D warnings
//! ```

pub mod terminal;
pub mod terminal_plugin;
