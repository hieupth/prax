//! prax-tui — the terminal face of prax, styled after Claude Code.
//!
//! # What this crate is
//!
//! A ratatui application with two interchangeable halves, both traits
//! so the four-tier test harness can drive everything headless:
//!
//! - [`EventSource`]: where key/mouse/resize events come from — the
//!   real crossterm stream, or a scripted list in tests
//! - [`ChatBackend`]: where turns run — the in-process stack (boots the
//!   Host like the CLI does), or a scripted fake in tests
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
//! prax-tui                        # interactive (real stack, real keys)
//! prax-tui --test-script <file>   # headless scripted run (fake backend)
//! ```

pub mod app;
pub mod backend;
pub mod blocks;
pub mod events;
pub mod render;
mod sanitize;
pub mod spinner;
pub mod theme;

pub use app::{App, Mode};
pub use backend::{ChatBackend, LocalBackend, SettledTool, TurnOutcome};
pub use blocks::{Block, Transcript};
pub use events::{EventSource, KeyEvent, Point, ScriptedEvents, TermEvent};
pub use theme::Theme;
