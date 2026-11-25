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
    /// A turn is running; typing composes the next prompt.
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

/// One queued turn: the user's text plus whatever session the app has
/// cached (None → the worker mints one through the backend).
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// The cached session id, when a previous turn minted one.
    pub session: Option<prax_contract::session::SessionId>,
    /// The user's message.
    pub text: String,
}

/// What the turn worker streams back to the UI.
#[derive(Debug)]
#[non_exhaustive]
pub enum TurnUpdate {
    /// An interim transcript block produced mid-turn.
    Block(crate::blocks::Block),
    /// The backend minted the conversation's session id (first turn).
    Session(prax_contract::session::SessionId),
    /// The turn settled: the UI leaves `Working` on this message.
    Done(Result<crate::backend::TurnOutcome, String>),
}

/// The UI side of the turn worker: submit requests, drain updates,
/// cancel the running turn. `cancel` works while a turn runs because
/// the shared backend takes `&self`.
pub struct TurnLink {
    requests: std::sync::mpsc::Sender<TurnRequest>,
    updates: std::sync::mpsc::Receiver<TurnUpdate>,
    backend: std::sync::Arc<dyn ChatBackend>,
}

impl TurnLink {
    /// Queue one turn; `Err` when the worker thread is gone.
    ///
    /// # Errors
    ///
    /// The worker no longer receives requests (it panicked or was
    /// torn down), human-readable.
    pub fn submit(
        &self,
        session: Option<prax_contract::session::SessionId>,
        text: String,
    ) -> Result<(), String> {
        self.requests
            .send(TurnRequest { session, text })
            .map_err(|error| format!("turn worker gone: {error}"))
    }

    /// The next streamed update, if one has arrived.
    #[must_use]
    pub fn try_update(&self) -> Option<TurnUpdate> {
        self.updates.try_recv().ok()
    }

    /// Best-effort cancel of the running turn (safe mid-turn).
    pub fn cancel(&self) {
        self.backend.cancel();
    }
}

impl std::fmt::Debug for TurnLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnLink").finish_non_exhaustive()
    }
}

/// The worker side, kept by the event loop's owner: cancel, then join
/// on shutdown so an in-flight turn can settle before teardown.
pub struct TurnWorker {
    requests: Option<std::sync::mpsc::Sender<TurnRequest>>,
    updates: Option<std::sync::mpsc::Receiver<TurnUpdate>>,
    backend: std::sync::Arc<dyn ChatBackend>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for TurnWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnWorker").finish_non_exhaustive()
    }
}

impl TurnWorker {
    /// Spawn the worker thread that owns turn execution.
    ///
    /// `ChatBackend::run_turn` is blocking, so it runs here — off the
    /// UI thread — streaming `Block` updates over an mpsc channel the
    /// event loop drains on `Tick`; `Working` flips back to `Input`
    /// when the `Done` message arrives.
    ///
    /// # Panics
    ///
    /// Panics if the worker thread cannot be spawned (thread
    /// resources exhausted).
    #[must_use]
    pub fn spawn(backend: std::sync::Arc<dyn ChatBackend>) -> Self {
        let (requests, requests_rx) = std::sync::mpsc::channel::<TurnRequest>();
        let (updates, updates_rx) = std::sync::mpsc::channel::<TurnUpdate>();
        let cancel = std::sync::Arc::clone(&backend);
        let handle = std::thread::Builder::new()
            .name("prax-tui-turns".to_owned())
            .spawn(move || worker_loop(&backend, &requests_rx, &updates))
            .expect("spawn the turn worker thread");
        Self {
            requests: Some(requests),
            updates: Some(updates_rx),
            backend: cancel,
            handle: Some(handle),
        }
    }

    /// Split into the UI link (for `App::attach_turns`) and the join
    /// handle (kept by the loop's owner).
    #[must_use]
    pub fn split(mut self) -> (TurnLink, TurnJoin) {
        let link = TurnLink {
            requests: self
                .requests
                .take()
                .unwrap_or_else(|| unreachable!("TurnWorker::split consumes a fresh worker")),
            updates: self
                .updates
                .take()
                .unwrap_or_else(|| unreachable!("TurnWorker::split consumes a fresh worker")),
            backend: std::sync::Arc::clone(&self.backend),
        };
        (
            link,
            TurnJoin {
                handle: self.handle.take(),
            },
        )
    }

    /// Best-effort cancel of the running turn (the shutdown path
    /// cancels through here before joining).
    pub fn cancel(&self) {
        self.backend.cancel();
    }

    /// Drop the request sender and wait for the worker to finish (an
    /// in-flight turn settles first).
    pub fn join(&mut self) {
        self.requests = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The join handle for the worker thread.
#[derive(Debug)]
pub struct TurnJoin {
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TurnJoin {
    /// Wait for the worker thread to exit (cancel first, or this
    /// waits out the running turn).
    pub fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The worker's request loop: one blocking turn at a time, every
/// panic settled as a `Done(Err)` so the UI never sticks in `Working`.
fn worker_loop(
    backend: &std::sync::Arc<dyn ChatBackend>,
    requests: &std::sync::mpsc::Receiver<TurnRequest>,
    updates: &std::sync::mpsc::Sender<TurnUpdate>,
) {
    while let Ok(request) = requests.recv() {
        let session = match request.session {
            Some(session) => session,
            None => match backend.new_session() {
                Ok(session) => {
                    let _ = updates.send(TurnUpdate::Session(session.clone()));
                    session
                }
                Err(error) => {
                    let _ = updates.send(TurnUpdate::Done(Err(error)));
                    continue;
                }
            },
        };
        let updates_for_sink = updates.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // The streaming form: backends with a live stream (the
            // in-process driver) deliver tool calls and assistant text
            // AS THEY LAND; the default backend delegates to plain
            // `run_turn` with the same sink and behaves exactly as
            // before.
            backend.run_turn_streaming(&session, &request.text, &mut |block| {
                let _ = updates_for_sink.send(TurnUpdate::Block(block));
            })
        }))
        .unwrap_or_else(|payload| Err(panic_message(&payload)));
        let _ = updates.send(TurnUpdate::Done(outcome));
    }
}

/// A panic payload as a human-readable string.
fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return format!("turn worker panicked: {text}");
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return format!("turn worker panicked: {text}");
    }
    "turn worker panicked".to_owned()
}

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
    /// submit and relayed back through `TurnUpdate::Session` (hunt: a
    /// fabricated uuid opened NOTHING — the driver failed every turn
    /// with "session does not exist").
    pub session: Option<prax_contract::session::SessionId>,
    /// The link to the turn worker, when one is attached. Turns run
    /// off the UI thread; events drain their updates.
    pub turns: Option<TurnLink>,
    /// Prompts queued while a turn was running (Enter in `Working`);
    /// the front one auto-submits when that turn settles.
    pub queue: std::collections::VecDeque<String>,
    /// The final text already streamed in as its own Assistant block
    /// this turn (`run_turn_streaming`): `Done` then finalizes without
    /// appending the same text a second time.
    streamed_final: Option<String>,
    /// Per-block rendered-line cache, maintained by the renderer.
    pub render_cache: crate::render::RenderCache,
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
            turns: None,
            queue: std::collections::VecDeque::new(),
            streamed_final: None,
            render_cache: crate::render::RenderCache::new(),
        }
    }

    /// Wire the app to a turn worker.
    pub fn attach_turns(&mut self, link: TurnLink) {
        self.turns = Some(link);
    }

    /// Handle one event; returns blocks the backend produced (for the
    /// scripted-E2E assertions) — the transcript already consumed
    /// them. Worker updates drain on every event, so `Tick` frames
    /// keep drawing (spinner advances, blocks stream in) while a turn
    /// runs off-thread.
    pub fn on_event(&mut self, event: TermEvent) -> Vec<crate::blocks::Block> {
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
            TermEvent::Key(key) => self.on_key(key),
        }
        self.drain_turns(&mut produced);
        produced
    }

    /// Apply everything the worker has streamed so far. The updates
    /// drain from the link first — applying them takes `&mut self`,
    /// which cannot nest under the link's borrow.
    fn drain_turns(&mut self, produced: &mut Vec<crate::blocks::Block>) {
        let Some(link) = &self.turns else {
            return;
        };
        let mut updates = Vec::new();
        while let Some(update) = link.try_update() {
            updates.push(update);
        }
        for update in updates {
            match update {
                TurnUpdate::Session(session) => self.session = Some(session),
                TurnUpdate::Block(block) => {
                    match &block {
                        crate::blocks::Block::User(text) => self.transcript.user(text.clone()),
                        crate::blocks::Block::Assistant(text) => {
                            self.transcript.assistant(text.clone());
                            self.streamed_final = Some(text.clone());
                        }
                        crate::blocks::Block::Thinking(text) => {
                            self.transcript.thinking(text.clone());
                        }
                        crate::blocks::Block::Note(text) => self.transcript.note(text.clone()),
                        crate::blocks::Block::ToolCall {
                            name,
                            summary,
                            body,
                            ..
                        } => {
                            self.transcript
                                .tool(name.clone(), summary.clone(), body.clone());
                        }
                    }
                    produced.push(block);
                }
                TurnUpdate::Done(Ok(settled)) => {
                    // The final text may have already streamed in as its
                    // own Assistant block mid-turn; `Done` still
                    // finalizes (counters, mode) but must not repeat it.
                    let already_streamed = self.streamed_final.as_deref()
                        == Some(settled.final_text.as_str())
                        && !settled.final_text.is_empty();
                    if !already_streamed {
                        self.transcript.assistant(settled.final_text);
                    }
                    self.streamed_final = None;
                    self.fill_settled_tool_bodies(&settled.tools);
                    let next = self.status.last_turn.map_or(1, |(t, _)| t + 1);
                    self.status.last_turn = Some((next, settled.steps));
                    self.mode = Mode::Input;
                }
                TurnUpdate::Done(Err(error)) => {
                    self.transcript.note(format!("turn lỗi: {error}"));
                    self.streamed_final = None;
                    self.mode = Mode::Input;
                }
            }
        }
        // A settled turn starts the front queued prompt immediately
        // (after Ok or Err alike). `submit` routes through the same
        // mpsc channel the worker already serializes on, so there is
        // no re-entrancy.
        if self.mode == Mode::Input
            && let Some(text) = self.queue.pop_front()
        {
            self.input = text;
            self.submit();
        }
    }

    /// Fill the streamed tool blocks that never received a body: the
    /// driver streams a call at ledger time, before its result exists,
    /// so bodies land only with the settled report. Only this turn's
    /// blocks fill — the scan stops at the user block that opened the
    /// turn — and each settled body is consumed once, matched by tool
    /// name. Both walks run in the SAME direction: the blocks and the
    /// settled tools are each in ledger order, so the k-th call pairs
    /// with the k-th settled tool. (ROUND 4: the blocks were walked in
    /// reverse while the tools were consumed forward — two same-named
    /// calls got each other's bodies.)
    fn fill_settled_tool_bodies(&mut self, tools: &[crate::backend::SettledTool]) {
        if tools.is_empty() {
            return;
        }
        let mut used = vec![false; tools.len()];
        for block in self.transcript.blocks.iter_mut().rev() {
            match block {
                crate::blocks::Block::User(_) => break,
                crate::blocks::Block::ToolCall { name, body, .. } if body.is_empty() => {
                    for (index, tool) in tools.iter().enumerate().rev() {
                        if !used[index] && &tool.name == name {
                            used[index] = true;
                            body.clone_from(&tool.body);
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn on_key(&mut self, key: crate::events::KeyEvent) {
        use crate::events::KeyEvent as K;
        match (&self.mode, key) {
            (_, K::Ctrl('c')) => self.quit = true,
            (_, K::Ctrl('o')) => self.transcript.toggle_last_tool(),
            // k/j scroll while a turn runs — the one mode where they
            // cannot mean typing (the help dialog names them).
            (Mode::Working, K::Char('k')) => self.transcript.scroll_up(),
            (Mode::Working, K::Char('j')) => self.transcript.scroll_down(),
            (Mode::Help, K::Char('?') | K::Esc) => self.mode = Mode::Input,
            // Esc while a turn runs cancels it (best effort); the turn
            // still settles through its own drive loop and the `Done`
            // message returns the app to Input.
            (Mode::Working, K::Esc) => {
                if let Some(link) = &self.turns {
                    link.cancel();
                }
            }
            (Mode::Input, K::Esc) => {
                self.input.clear();
                self.cursor = 0;
            }
            // LEDGER (round 3): arrows moved nothing — the cursor was
            // reachable only by typing and backspace. Char-index steps,
            // saturating at both ends; Home/End jump.
            (Mode::Input, K::Named("left")) => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            (Mode::Input, K::Named("right")) => {
                let len = self.input.chars().count();
                self.cursor = self.cursor.saturating_add(1).min(len);
            }
            (Mode::Input, K::Named("home")) => self.cursor = 0,
            (Mode::Input, K::Named("end")) => {
                self.cursor = self.input.chars().count();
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
                self.submit();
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
            // ATTACK (hunt): the placeholder and the status line
            // advertise `?` for help, but no arm matched it — the
            // character typed instead. Only on an empty line, so a `?`
            // typed after text stays an ordinary character.
            (Mode::Input, K::Char('?')) if self.input.is_empty() => {
                self.mode = Mode::Help;
            }
            (Mode::Input | Mode::Working, K::Char(c)) => {
                // ATTACK (hunt, high): `cursor` is a CHAR index but
                // String::insert/remove take BYTE indices — Vietnamese
                // input corrupted the line after the first multibyte
                // char. Work in chars, join at the end.
                let mut chars: Vec<char> = self.input.chars().collect();
                chars.insert(self.cursor.min(chars.len()), c);
                self.input = chars.into_iter().collect();
                self.cursor += 1;
            }
            (Mode::Input | Mode::Working, K::Backspace) => {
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
                self.submit();
            }
            (Mode::Working, K::Enter) if !self.input.is_empty() => {
                // Hold the next prompt; `drain_turns` submits it when
                // the running turn settles.
                self.queue.push_back(std::mem::take(&mut self.input));
                self.cursor = 0;
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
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
        // A real turn: hand it to the worker and show the spinner —
        // this key handler returns immediately, so frames keep
        // drawing. The session id comes from the backend: the worker
        // mints one when the app has none cached.
        self.transcript.user(text.clone());
        self.mode = Mode::Working;
        self.spinner = crate::spinner::Spinner::new();
        let Some(link) = &self.turns else {
            self.transcript.note("no turn worker attached".to_owned());
            self.mode = Mode::Input;
            return;
        };
        if let Err(error) = link.submit(self.session.clone(), text) {
            self.transcript.note(format!("turn lỗi: {error}"));
            self.mode = Mode::Input;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::KeyEvent as K;

    /// ATTACK (hunt): the input placeholder and the status line
    /// advertise `?` as the help key, but no arm matched it — the
    /// character typed into the line instead. Help opens only on an
    /// EMPTY line, so a `?` typed after text stays an ordinary
    /// character.
    #[test]
    fn question_mark_on_empty_input_opens_help() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('?')));
        assert_eq!(app.mode, Mode::Help, "? on an empty line opens help");
        assert!(app.input.is_empty(), "nothing was typed");

        app.on_event(TermEvent::Key(K::Char('?')));
        assert_eq!(app.mode, Mode::Input, "? closes help again");

        app.on_event(TermEvent::Key(K::Char('a')));
        app.on_event(TermEvent::Key(K::Char('?')));
        assert_eq!(app.mode, Mode::Input, "? after text does not open help");
        assert_eq!(app.input, "a?", "? typed into a non-empty line");
        assert_eq!(app.cursor, 2, "cursor after the typed characters");
    }

    /// LEDGER (round 3): events.rs mapped `Named(left/right)` but the
    /// app had no Input arms — the cursor moved only by typing and
    /// backspace. Arrows step one char, saturating at the ends;
    /// Home/End jump to the ends.
    #[test]
    fn arrow_keys_and_home_end_move_the_input_cursor() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        for c in "abc".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        assert_eq!(app.cursor, 3, "typed to the end");
        app.on_event(TermEvent::Key(K::Named("left")));
        app.on_event(TermEvent::Key(K::Named("left")));
        assert_eq!(app.cursor, 1, "left steps back one char");
        app.on_event(TermEvent::Key(K::Named("left")));
        app.on_event(TermEvent::Key(K::Named("left")));
        assert_eq!(app.cursor, 0, "left saturates at the start");
        app.on_event(TermEvent::Key(K::Char('^')));
        assert_eq!(app.input, "^abc", "insert at the moved cursor");
        assert_eq!(app.cursor, 1);
        app.on_event(TermEvent::Key(K::Named("end")));
        assert_eq!(app.cursor, 4, "end jumps to the char count");
        app.on_event(TermEvent::Key(K::Named("right")));
        assert_eq!(app.cursor, 4, "right saturates at the char count");
        app.on_event(TermEvent::Key(K::Named("home")));
        assert_eq!(app.cursor, 0, "home jumps to the start");
        app.on_event(TermEvent::Key(K::Named("left")));
        app.on_event(TermEvent::Key(K::Named("right")));
        assert_eq!(app.cursor, 1, "right steps forward from home");
        app.on_event(TermEvent::Key(K::Backspace));
        assert_eq!(app.input, "abc", "backspace removes before the cursor");
        assert_eq!(app.cursor, 0);
    }

    /// The help dialog advertises k/j as scroll keys, but nothing was
    /// bound. They scroll while a turn runs — the one mode where they
    /// cannot mean typing — and typing `k` on the input line is
    /// untouched.
    #[test]
    fn k_and_j_scroll_the_transcript_while_working() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('k')));
        assert_eq!(app.input, "k", "k types while idle");

        app.mode = Mode::Working;
        app.transcript.note("một");
        app.on_event(TermEvent::Key(K::Char('k')));
        assert_eq!(app.transcript.scroll, 3, "k scrolls while working");
        app.on_event(TermEvent::Key(K::Char('j')));
        assert_eq!(app.transcript.scroll, 0, "j scrolls back down");
    }

    /// A streaming backend: two same-named tool calls stream (ledger
    /// order), then the turn settles with both bodies — the pairing the
    /// body fill must get right.
    struct TwoRunsBackend;

    impl ChatBackend for TwoRunsBackend {
        fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
            Ok(prax_contract::session::SessionId(uuid::Uuid::new_v4()))
        }

        fn run_turn(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            _sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
        ) -> Result<crate::backend::TurnOutcome, String> {
            unreachable!("run_turn_streaming is the path under test")
        }

        fn run_turn_streaming(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
        ) -> Result<crate::backend::TurnOutcome, String> {
            for summary in ["pwd", "ls"] {
                sink(crate::blocks::Block::ToolCall {
                    name: "builtin/run".to_owned(),
                    summary: summary.to_owned(),
                    body: String::new(),
                    expanded: false,
                });
            }
            Ok(crate::backend::TurnOutcome {
                final_text: "done".to_owned(),
                steps: 3,
                tools: vec![
                    crate::backend::SettledTool {
                        name: "builtin/run".to_owned(),
                        body: "BODY-OF-PWD".to_owned(),
                    },
                    crate::backend::SettledTool {
                        name: "builtin/run".to_owned(),
                        body: "BODY-OF-LS".to_owned(),
                    },
                ],
            })
        }

        fn cancel(&self) {}

        fn label(&self) -> String {
            "scripted".to_owned()
        }
    }

    /// ROUND 4: two same-named tool calls in one turn. The streamed
    /// blocks and the settled tools are EACH in ledger order, so the
    /// pwd call must land BODY-OF-PWD and the ls call BODY-OF-LS —
    /// walking the blocks in reverse while consuming the settled vec
    /// forward gave each header the OTHER call's body (verified
    /// through `TurnWorker::spawn`, the live path).
    #[test]
    fn two_same_named_tool_bodies_land_under_their_own_headers() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(std::sync::Arc::new(TwoRunsBackend)).split();
        app.attach_turns(link);
        app.on_event(TermEvent::Key(K::Char('g')));
        app.on_event(TermEvent::Key(K::Enter));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.mode != Mode::Input && std::time::Instant::now() < deadline {
            app.on_event(TermEvent::Tick);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // Drop the request sender first: the worker exits its recv loop
        // only when every sender is gone, so joining without this
        // waits forever.
        app.turns = None;
        join.join();

        let calls: Vec<(&str, &str, &str)> = app
            .transcript
            .blocks
            .iter()
            .filter_map(|block| match block {
                crate::blocks::Block::ToolCall {
                    name,
                    summary,
                    body,
                    ..
                } => Some((name.as_str(), summary.as_str(), body.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(app.mode, Mode::Input, "the turn settled");
        assert_eq!(
            calls,
            vec![
                ("builtin/run", "pwd", "BODY-OF-PWD"),
                ("builtin/run", "ls", "BODY-OF-LS"),
            ],
            "each header carries its own settled body: {calls:?}"
        );
    }
}
