//! prax-shell — the terminal engine: per-agent persistent bash contexts
//! behind the contract `terminal-executor` seam.
//!
//! # What this crate is
//!
//! The engine only: persistent per-agent bash state (cwd and exports
//! survive across commands), process-group reaping on timeout, bounded
//! output. [`terminal_plugin`] adapts it onto the contract
//! `prax/terminal-executor` trait, and only there — command tools
//! (`builtin/run`) take the trait and never name this crate, so a
//! sandbox or PTY engine can replace this one without touching a
//! consumer.
//!
//! The command tool (`builtin/run`) lives in `prax-builtin-tools`,
//! not here — the engine stays swappable precisely because the tool
//! does not live in its pocket.
//!
//! [`background`] is the tracked background-task registry beside the
//! engine: long-running commands (dev servers, watchers) spawn with a
//! task id, stream a bounded output tail, and stop on demand — the
//! contract `prax/background-registry` trait, carried beside the
//! terminal executor.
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
