//! prax-shell — the terminal engine: per-agent persistent bash contexts
//! behind the contract `terminal-executor` seam.
//!
//! # What this crate is
//!
//! The engine only: persistent per-agent bash state (cwd and exports
//! survive across commands), process-group reaping on timeout, bounded
//! output. [`terminal_plugin`] publishes it behind the contract
//! `prax/terminal-executor` seam, and only there — command tools
//! (`builtin/run`) resolve the seam and never name this crate, so a
//! sandbox or PTY engine can replace this one without touching a
//! consumer.
//!
//! The bash TOOL that used to live here moved to `prax-builtin-tools`
//! (`builtin/run`) — the engine stays swappable precisely because the
//! tool does not live in its pocket.
//!
//! [`background`] is the tracked background-task registry beside the
//! engine: long-running commands (dev servers, watchers) spawn with a
//! task id, stream a bounded output tail, and stop on demand — the
//! contract `prax/background-registry` seam, published beside the
//! terminal-executor slot.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-shell
//! cargo clippy -p prax-shell --all-targets -- -D warnings
//! ```

pub mod background;
pub mod terminal;
pub mod terminal_plugin;
