//! App state: one conversation, one input line, a mode stack.

use crate::backend::ChatBackend;
use crate::blocks::Transcript;
use crate::events::TermEvent;
use crate::spinner::Spinner;
use crate::theme::Theme;

/// What the app is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Typing into the input box.
    Input,
    /// A turn is running (input box shows the spinner row).
    Working,
    /// The slash-command menu is open over the input.
    SlashMenu,
    /// Help dialog (`?`).
    Help,
}

/// The commands the slash menu offers.
pub const SLASH_COMMANDS: [(&str, &str); 3] = [
    ("help", "mở phần hướng dẫn"),
    ("clear", "xoá transcript"),
    ("theme", "đổi bảng màu (dark/warm)"),
];

/// The whole application state. Renderers read it; the event loop
/// mutates it.
#[expect(
    missing_debug_implementations,
    reason = "Transcript/Theme are user-facing render state; Debug adds nothing"
)]
pub struct App {
    /// The transcript view model.
    pub transcript: Transcript,
    /// The input line under the cursor.
    pub input: String,
    /// The cursor position in `input` (char index).
    pub cursor: usize,
    /// Current mode.
    pub mode: Mode,
    /// The selected slash command (in `SlashMenu`).
    pub slash_selected: usize,
    /// Spinner state while Working.
    pub spinner: Spinner,
    /// The theme in use.
    pub theme: Theme,
    /// Which theme by name (for /theme cycling).
    pub theme_name: String,
    /// Status line facts: model label, directory, turn/step counters.
    pub status: Status,
    /// Exit requested.
    pub quit: bool,
    /// The conversation's session id, minted by the backend on first
    /// submit (hunt: a fabricated uuid opened NOTHING — the driver
    /// failed every turn with "session does not exist").
    pub session: Option<prax_contract::session::SessionId>,
}

/// Status line facts.
#[derive(Debug, Clone)]
pub struct Status {
    /// The backend label (model name).
    pub model: String,
    /// The workspace directory basename.
    pub dir: String,
    /// The last settled turn number and its step count.
    pub last_turn: Option<(u64, usize)>,
}

impl App {
    /// A fresh app over `dir` (workspace basename) and `model`.
    #[must_use]
    pub fn new(dir: String, model: String) -> Self {
        Self {
            transcript: Transcript::new(),
            input: String::new(),
            cursor: 0,
            mode: Mode::Input,
            slash_selected: 0,
            spinner: Spinner::new(),
            theme: Theme::claude_dark(),
            theme_name: "dark".to_owned(),
            status: Status {
                model,
                dir,
                last_turn: None,
            },
            quit: false,
            session: None,
        }
    }

    /// Handle one event against `backend`; returns blocks the backend
    /// produced (for the scripted-E2E assertions) — the transcript
    /// already consumed them.
    pub fn on_event(
        &mut self,
        event: TermEvent,
        backend: &mut dyn ChatBackend,
    ) -> Vec<crate::blocks::Block> {
        let mut produced = Vec::new();
        match event {
            TermEvent::Tick => {
                if self.mode == Mode::Working {
                    self.spinner.tick();
                }
            }
            TermEvent::ScrollUp => self.transcript.scroll_up(),
            TermEvent::ScrollDown => self.transcript.scroll_down(),
            TermEvent::Resized(..) => {}
            TermEvent::Key(key) => self.on_key(key, backend, &mut produced),
        }
        produced
    }

    fn on_key(
        &mut self,
        key: crate::events::KeyEvent,
        backend: &mut dyn ChatBackend,
        produced: &mut Vec<crate::blocks::Block>,
    ) {
        use crate::events::KeyEvent as K;
        match (&self.mode, key) {
            (_, K::Ctrl('c')) => self.quit = true,
            (_, K::Ctrl('o')) => self.transcript.toggle_last_tool(),
            (Mode::Help, K::Char('?') | K::Esc) => self.mode = Mode::Input,
            (Mode::Input, K::Esc) => {
                if self.mode == Mode::Working {
                    backend.cancel();
                }
                self.input.clear();
                self.cursor = 0;
            }
            (Mode::SlashMenu, K::Named("up")) => {
                self.slash_selected = self.slash_selected.saturating_sub(1);
            }
            (Mode::SlashMenu, K::Named("down")) => {
                self.slash_selected = (self.slash_selected + 1).min(SLASH_COMMANDS.len() - 1);
            }
            (Mode::SlashMenu, K::Enter) => {
                let (name, _) = SLASH_COMMANDS[self.slash_selected];
                self.input = format!("/{name}");
                self.mode = Mode::Input;
                self.submit(backend, produced);
            }
            (Mode::SlashMenu, K::Esc) => {
                self.mode = Mode::Input;
                self.input.clear();
            }
            (Mode::Input, K::Char('/')) if self.input.is_empty() => {
                self.input.push('/');
                self.cursor = 1;
                self.mode = Mode::SlashMenu;
                self.slash_selected = 0;
            }
            (Mode::Input, K::Char(c)) => {
                // ATTACK (hunt, high): `cursor` is a CHAR index but
                // String::insert/remove take BYTE indices — Vietnamese
                // input corrupted the line after the first multibyte
                // char. Work in chars, join at the end.
                let mut chars: Vec<char> = self.input.chars().collect();
                chars.insert(self.cursor.min(chars.len()), c);
                self.input = chars.into_iter().collect();
                self.cursor += 1;
            }
            (Mode::Input, K::Backspace) => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    let mut chars: Vec<char> = self.input.chars().collect();
                    if self.cursor < chars.len() {
                        chars.remove(self.cursor);
                    }
                    self.input = chars.into_iter().collect();
                }
            }
            (Mode::Input, K::Enter) if !self.input.is_empty() => {
                self.submit(backend, produced);
            }
            _ => {}
        }
    }

    fn submit(&mut self, backend: &mut dyn ChatBackend, produced: &mut Vec<crate::blocks::Block>) {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        if text == "/help" {
            self.mode = Mode::Help;
            return;
        }
        if text == "/clear" {
            self.transcript = Transcript::new();
            self.mode = Mode::Input;
            return;
        }
        if text == "/theme" {
            self.theme = if self.theme_name == "dark" {
                self.theme_name = std::borrow::Cow::Borrowed("warm").into_owned();
                Theme::warm()
            } else {
                self.theme_name = std::borrow::Cow::Borrowed("dark").into_owned();
                Theme::claude_dark()
            };
            self.mode = Mode::Input;
            return;
        }
        if text.starts_with('/') {
            self.transcript.note(format!("lệnh không biết: {text}"));
            self.mode = Mode::Input;
            return;
        }
        self.transcript.user(text.clone());
        self.mode = Mode::Working;
        self.spinner = crate::spinner::Spinner::new();
        let session = self
            .session
            .get_or_insert_with(|| prax_contract::session::SessionId(uuid::Uuid::new_v4()))
            .to_owned();
        match backend.run_turn(&session, &text, &mut |block| {
            produced.push(block.clone());
            match block {
                crate::blocks::Block::User(t) => self.transcript.user(t),
                crate::blocks::Block::Assistant(t) => self.transcript.assistant(t),
                crate::blocks::Block::Thinking(t) => self.transcript.thinking(t),
                crate::blocks::Block::Note(t) => self.transcript.note(t),
                crate::blocks::Block::ToolCall {
                    name,
                    summary,
                    body,
                    ..
                } => {
                    self.transcript.tool(name, summary, body);
                }
            }
        }) {
            Ok(outcome) => {
                self.transcript.assistant(outcome.final_text.clone());
                let next = self.status.last_turn.map_or(1, |(t, _)| t + 1);
                self.status.last_turn = Some((next, outcome.steps));
                self.mode = Mode::Input;
            }
            Err(error) => {
                self.transcript.note(format!("turn lỗi: {error}"));
                self.mode = Mode::Input;
            }
        }
    }
}
