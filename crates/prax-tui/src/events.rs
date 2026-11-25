//! Event sources: the real crossterm stream, or a scripted list.

use std::time::Duration;

/// One key press, terminal-agnostic (what the app logic consumes).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyEvent {
    /// A plain character.
    Char(char),
    /// Enter.
    Enter,
    /// Shift+Enter (multi-line input: insert a newline instead of
    /// submitting).
    ShiftEnter,
    /// Escape.
    Esc,
    /// Backspace.
    Backspace,
    /// An arrow or named key by its crossterm name.
    Named(&'static str),
    /// Ctrl + a character.
    Ctrl(char),
}

/// A mouse scroll step at a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    /// Column.
    pub x: u16,
    /// Row.
    pub y: u16,
}

/// Everything the app loop reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TermEvent {
    /// A key press.
    Key(KeyEvent),
    /// Mouse wheel up (scroll the transcript).
    ScrollUp,
    /// Mouse wheel down.
    ScrollDown,
    /// The user pasted text (bracketed paste); newlines are still raw —
    /// the consumer decides how to fold them into its line model.
    Paste(String),
    /// The terminal was resized to (width, height).
    Resized(u16, u16),
    /// A tick: animations advance, waits re-check.
    Tick,
}

/// Where events come from. Production reads crossterm; tests feed a
/// script with implied ticks between keys.
pub trait EventSource: Send + 'static {
    /// Block until the next event (or a tick deadline passes).
    fn next_event(&mut self) -> TermEvent;
}

/// The scripted source for tests and `--test-script`: plays the list,
/// inserting a tick between events so the loop advances.
pub struct ScriptedEvents {
    script: std::collections::VecDeque<TermEvent>,
}

impl std::fmt::Debug for ScriptedEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedEvents")
            .field("remaining", &self.script.len())
            .finish()
    }
}

impl ScriptedEvents {
    /// Play exactly these events (a trailing tick is appended).
    #[must_use]
    pub fn new(events: Vec<TermEvent>) -> Self {
        let mut script = std::collections::VecDeque::new();
        for event in events {
            script.push_back(event);
            script.push_back(TermEvent::Tick);
        }
        script.push_back(TermEvent::Tick);
        Self { script }
    }

    /// Whether the script has played out.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.script.is_empty()
    }
}

impl EventSource for ScriptedEvents {
    fn next_event(&mut self) -> TermEvent {
        self.script.pop_front().unwrap_or(TermEvent::Tick)
    }
}

/// The real crossterm source: raw-mode keys, mouse wheel, bracketed
/// paste, resize, and a 50 ms tick so spinners animate.
pub struct CrosstermEvents {
    timeout: Duration,
}

impl std::fmt::Debug for CrosstermEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrosstermEvents")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl CrosstermEvents {
    /// Start reading; call after entering raw mode.
    #[must_use]
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_millis(50),
        }
    }
}

impl Default for CrosstermEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl EventSource for CrosstermEvents {
    fn next_event(&mut self) -> TermEvent {
        if !crossterm::event::poll(self.timeout).unwrap_or(false) {
            return TermEvent::Tick;
        }
        match crossterm::event::read() {
            Ok(crossterm::event::Event::Key(key)) => {
                use crossterm::event::{KeyCode as C, KeyModifiers as M};
                if key.modifiers.contains(M::CONTROL)
                    && let C::Char(c) = key.code
                {
                    return TermEvent::Key(KeyEvent::Ctrl(c));
                }
                if key.code == C::Enter && key.modifiers.contains(M::SHIFT) {
                    return TermEvent::Key(KeyEvent::ShiftEnter);
                }
                match key.code {
                    C::Char(c) => TermEvent::Key(KeyEvent::Char(c)),
                    C::Enter => TermEvent::Key(KeyEvent::Enter),
                    C::Esc => TermEvent::Key(KeyEvent::Esc),
                    C::Backspace => TermEvent::Key(KeyEvent::Backspace),
                    C::Up => TermEvent::Key(KeyEvent::Named("up")),
                    C::Down => TermEvent::Key(KeyEvent::Named("down")),
                    C::Left => TermEvent::Key(KeyEvent::Named("left")),
                    C::Right => TermEvent::Key(KeyEvent::Named("right")),
                    C::Home => TermEvent::Key(KeyEvent::Named("home")),
                    C::End => TermEvent::Key(KeyEvent::Named("end")),
                    C::Tab => TermEvent::Key(KeyEvent::Named("tab")),
                    _ => TermEvent::Tick,
                }
            }
            Ok(crossterm::event::Event::Mouse(mouse)) => match mouse.kind {
                crossterm::event::MouseEventKind::ScrollUp => TermEvent::ScrollUp,
                crossterm::event::MouseEventKind::ScrollDown => TermEvent::ScrollDown,
                _ => TermEvent::Tick,
            },
            Ok(crossterm::event::Event::Paste(text)) => TermEvent::Paste(text),
            Ok(crossterm::event::Event::Resize(w, h)) => TermEvent::Resized(w, h),
            _ => TermEvent::Tick,
        }
    }
}
