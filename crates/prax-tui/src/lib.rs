//! prax-tui — the terminal face of prax, styled after Claude Code: a
//! PURE frontend-gateway client. Every UI fact reaches the agent ONLY
//! through the gateway's HTTP+SSE face; this crate boots nothing and
//! calls no engine.
//!
//! # What this crate is
//!
//! A ratatui application with two interchangeable halves, both traits
//! so the four-tier test harness can drive everything headless:
//!
//! - [`EventSource`]: where key/mouse/resize events come from — the
//!   real crossterm stream, or a scripted list in tests
//! - [`ChatBackend`]: where turns run — the gateway client
//!   ([`GatewayBackend`]), or a scripted fake in tests
//!
//! Hosts: [`run_against`] is the one blocking entry for a host that
//! already runs a gateway (the `prax --tui` composition root calls
//! it); the standalone `prax-tui` binary is a thin shell over it,
//! reading the gateway endpoint from `PRAX_PORT` and
//! `PRAX_GATEWAY_TOKEN`.
//!
//! The visual language (Claude Code's): a bottom input box with `❯`,
//! markdown-rendered assistant text, `✻` thinking lines, `⏺` tool
//! blocks that collapse by default (Ctrl+O expands), diff coloring for
//! fenced edits, a spinning status glyph with Vietnamese status
//! sentences, and a status line (model · dir · branch · turn/step).
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tui          # L1-L3: widgets, goldens, scripted E2E
//! prax-tui                        # interactive against a running gateway
//! prax-tui --test-script <file>   # headless scripted run (fake backend)
//! ```

mod run;

pub mod app;
pub mod backend;
pub mod blocks;
pub mod events;
pub mod gateway;
pub mod render;
mod sanitize;
pub mod spinner;
pub mod theme;

pub use app::{App, Mode};
pub use backend::{ChatBackend, ReplayedConversation, SettledTool, StreamEvent, TurnOutcome};
pub use blocks::{Block, Transcript};
pub use events::{EventSource, KeyEvent, Point, ScriptedEvents, TermEvent};
pub use gateway::{GatewayBackend, Resume};
pub use run::run_against;
pub use theme::Theme;
