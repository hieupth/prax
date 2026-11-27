//! The transcript view model: session life as a list of renderable
//! blocks.
//!
//! Every string that enters a block passes
//! [`sanitize_terminal_text`](crate::sanitize::sanitize_terminal_text)
//! first — the one choke point that keeps model- or tool-supplied
//! terminal escape sequences (OSC 52 clipboard writes, title spoofing,
//! device queries) from reaching the operator's terminal. Typed input
//! needs no such care but rides the same gate.

use crate::sanitize::sanitize_terminal_text;

/// One renderable line of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Block {
    /// The user's message: bold `❯` + text.
    User(String),
    /// Assistant text, markdown-flavored (headers, code spans, lists).
    Assistant(String),
    /// A dimmed thinking line with `✻`.
    Thinking(String),
    /// A tool call: `⏺` + colored name + args summary; collapses to one
    /// line by default (Ctrl+O expands the output).
    ToolCall {
        /// The tool's full name, e.g. `builtin/run`.
        name: String,
        /// A one-line argument summary, e.g. `pwd` or `src/main.rs`.
        summary: String,
        /// The bounded result body (hidden until expanded).
        body: String,
        /// Whether the block is expanded.
        expanded: bool,
    },
    /// A system note (turn settled, teardown, errors) in dim text.
    Note(String),
}

/// The scrollable list of blocks plus the scroll offset (rows from the
/// bottom; 0 = pinned to the newest).
#[derive(Debug, Default)]
pub struct Transcript {
    /// Blocks, oldest first.
    pub blocks: Vec<Block>,
    /// Rows scrolled up from the bottom; any key or new block resets it.
    pub scroll: u16,
}

impl Transcript {
    /// An empty transcript.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a user message.
    pub fn user(&mut self, text: impl Into<String>) {
        self.blocks
            .push(Block::User(sanitize_terminal_text(&text.into())));
        self.scroll = 0;
    }

    /// Append assistant text.
    pub fn assistant(&mut self, text: impl Into<String>) {
        self.blocks
            .push(Block::Assistant(sanitize_terminal_text(&text.into())));
        self.scroll = 0;
    }

    /// Append a thinking line.
    pub fn thinking(&mut self, text: impl Into<String>) {
        self.blocks
            .push(Block::Thinking(sanitize_terminal_text(&text.into())));
        self.scroll = 0;
    }

    /// Append a tool call (collapsed).
    pub fn tool(
        &mut self,
        name: impl Into<String>,
        summary: impl Into<String>,
        body: impl Into<String>,
    ) {
        self.blocks.push(Block::ToolCall {
            name: sanitize_terminal_text(&name.into()),
            summary: sanitize_terminal_text(&summary.into()),
            body: sanitize_terminal_text(&body.into()),
            expanded: false,
        });
        self.scroll = 0;
    }

    /// Append a system note.
    pub fn note(&mut self, text: impl Into<String>) {
        self.blocks
            .push(Block::Note(sanitize_terminal_text(&text.into())));
        self.scroll = 0;
    }

    /// Toggle expansion of the last tool block (Ctrl+O).
    pub fn toggle_last_tool(&mut self) {
        for block in self.blocks.iter_mut().rev() {
            if let Block::ToolCall { expanded, .. } = block {
                *expanded = !*expanded;
                return;
            }
        }
    }

    /// Scroll up one row (mouse wheel, `k`).
    pub fn scroll_up(&mut self) {
        self.scroll = self.scroll.saturating_add(3);
    }

    /// Scroll down one row.
    pub fn scroll_down(&mut self) {
        self.scroll = self.scroll.saturating_sub(3);
    }
}
