//! App state: one conversation, one input line, a mode stack.

use crate::backend::ChatBackend;
use crate::blocks::Transcript;
use crate::events::TermEvent;
use crate::spinner::Spinner;
use crate::theme::Theme;

/// IMAGE PASTE (p2): the visible token a binary image paste collapses
/// to — it rides the submitted prompt so the attachment is honestly
/// noted (full multimodal send is roadmap).
const IMAGE_PASTE_PLACEHOLDER: &str = "[ảnh đính kèm]";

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
    /// Browsing the transcript full-screen (Ctrl+R, /scroll): k/j or
    /// the arrows scroll, `/pattern` + Enter jumps to the next match,
    /// Esc-Esc returns to Input.
    Transcript,
}

/// What one slash command does when submitted: it owns the whole
/// `App` mutation for that command (the note it renders, the mode it
/// leaves).
pub type SlashAction = fn(&mut App);

/// The slash-command table: one source for the menu, the help dialog,
/// AND the submit dispatch — a new command is one row here plus its
/// action fn, nowhere else.
pub const SLASH_COMMANDS: [(&str, &str, SlashAction); 11] = [
    ("help", "mở phần hướng dẫn", slash_help),
    ("clear", "xoá transcript (chỉ hiển thị)", slash_clear),
    ("theme", "đổi bảng màu (dark/warm)", slash_theme),
    ("compact", "nén ngữ cảnh phiên hiện tại", slash_compact),
    ("session", "phiên durable mới", slash_session),
    ("exit", "thoát (như Ctrl+C)", slash_exit),
    (
        "mode",
        "đổi chế độ quyền (default → plan → accept-edits) — cần /trust trước",
        slash_mode,
    ),
    (
        "rewind",
        "hoàn tác lần sửa file gần nhất (builtin/rewind)",
        slash_rewind,
    ),
    ("scroll", "chế độ cuộn transcript (Ctrl+R)", slash_scroll),
    ("model", "hiện định tuyến mô hình đã cấu hình", slash_model),
    (
        "trust",
        "tin cậy workspace này (bỏ chế độ hạn chế)",
        slash_trust,
    ),
];

/// The rows of [`SLASH_COMMANDS`] whose name starts with `filter`
/// (case-insensitive), in table order — the slash menu's visible rows
/// for the text typed so far. One source for the key handling and the
/// renderer, so the menu cannot drift from what Enter runs.
pub(crate) fn filtered_slash_rows(filter: &str) -> Vec<usize> {
    let prefix = filter.to_lowercase();
    SLASH_COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, (name, _, _))| name.to_lowercase().starts_with(&prefix))
        .map(|(index, _)| index)
        .collect()
}

/// The permission modes `/mode` cycles, in cycle order. `permissive`
/// stays out of the cycle — it is the headless boot posture, never a
/// stop; a boot in `permissive` enters the cycle at `default`. While
/// the workspace is UNTRUSTED the command does not cycle at all (see
/// [`slash_mode`]) — the honest offer is no offer.
const MODE_CYCLE: [&str; 3] = ["default", "plan", "accept-edits"];

/// The next mode in `cycle` after `current`; a current outside the
/// cycle (the permissive boot, the untrusted label) enters at the head.
fn next_mode(current: &str, cycle: &[&'static str]) -> &'static str {
    let index = cycle
        .iter()
        .position(|mode| *mode == current)
        .map_or(0, |at| (at + 1) % cycle.len());
    cycle[index]
}

fn slash_help(app: &mut App) {
    app.mode = Mode::Help;
}

fn slash_clear(app: &mut App) {
    // View-only: the durable log is untouched — `/session` is the
    // durable equivalent.
    app.transcript = Transcript::new();
    app.mode = Mode::Input;
}

fn slash_theme(app: &mut App) {
    app.theme = if app.theme_name == "dark" {
        "warm".clone_into(&mut app.theme_name);
        Theme::warm()
    } else {
        "dark".clone_into(&mut app.theme_name);
        Theme::claude_dark()
    };
    app.mode = Mode::Input;
}

fn slash_compact(app: &mut App) {
    app.mode = Mode::Input;
    let Some(session) = app.session.clone() else {
        app.transcript
            .note("chưa có phiên để nén — hãy chạy một turn trước".to_owned());
        return;
    };
    let Some(link) = &app.turns else {
        app.transcript.note("no turn worker attached".to_owned());
        return;
    };
    // The compactor runs on this thread like every other slash
    // command; it never overlaps a turn (the queue only drains while
    // the app is idle).
    match link.compact(&session) {
        Ok(outcome) => app.transcript.note(outcome),
        Err(error) => app.transcript.note(format!("nén lỗi: {error}")),
    }
}

fn slash_session(app: &mut App) {
    app.mode = Mode::Input;
    let Some(link) = &app.turns else {
        app.transcript.note("no turn worker attached".to_owned());
        return;
    };
    match link.new_conversation() {
        Ok(session) => {
            app.session = Some(session);
            app.transcript = Transcript::new();
        }
        Err(error) => app.transcript.note(format!("phiên lỗi: {error}")),
    }
}

fn slash_exit(app: &mut App) {
    app.quit = true;
}

/// `/rewind`: undo the session's most recent file mutation through the
/// SAME `builtin/rewind` invoke path a model call takes — one command,
/// no interactive picker. The outcome (or the refusal) lands in the
/// transcript as a note.
fn slash_rewind(app: &mut App) {
    app.mode = Mode::Input;
    let Some(session) = app.session.clone() else {
        app.transcript
            .note("chưa có phiên để hoàn tác — hãy chạy một turn trước".to_owned());
        return;
    };
    let Some(link) = &app.turns else {
        app.transcript.note("no turn worker attached".to_owned());
        return;
    };
    // Runs on this thread like every other slash command; it never
    // overlaps a turn (the queue only drains while the app is idle).
    match link.rewind_latest(&session) {
        Ok(outcome) => app.transcript.note(outcome),
        Err(error) => app.transcript.note(format!("hoàn tác lỗi: {error}")),
    }
}

fn slash_mode(app: &mut App) {
    app.mode = Mode::Input;
    let Some(link) = &app.turns else {
        app.transcript.note("no turn worker attached".to_owned());
        return;
    };
    // The trust ceiling shapes the offer: while untrusted the
    // composition refuses EVERY switch, so the command offers nothing
    // (fx1-honest-offer — the old restricted cycle advertised stops the
    // seam would refuse) and says so in one note. After `/trust` the
    // full cycle returns.
    if !link.is_trusted() {
        app.transcript
            .note("chưa thể đổi chế độ quyền trước khi /trust".to_owned());
        return;
    }
    let next = next_mode(&link.mode(), &MODE_CYCLE);
    match link.set_mode(next) {
        Ok(note) => {
            app.status.mode = Some(next.to_owned());
            app.transcript.note(note);
        }
        Err(error) => app.transcript.note(format!("chế độ lỗi: {error}")),
    }
}

/// `/trust` (pd6-trust): persist the workspace trust marker and lift
/// the restricted boot to the default posture. The status line's mode
/// slot re-seeds from the backend's truth, so "chưa tin cậy" turns
/// into "default" in the same frame.
fn slash_trust(app: &mut App) {
    app.mode = Mode::Input;
    let Some(link) = &app.turns else {
        app.transcript.note("no turn worker attached".to_owned());
        return;
    };
    match link.trust() {
        Ok(note) => {
            app.status.mode = Some(link.mode());
            app.transcript.note(note);
        }
        Err(error) => app.transcript.note(format!("tin cậy lỗi: {error}")),
    }
}

/// `/scroll`: enter the transcript scroll mode (same as Ctrl+R). The
/// keys live there; the input box becomes the hint/search line.
fn slash_scroll(app: &mut App) {
    app.mode = Mode::Transcript;
}

/// `/model`: show the configured route as a note. Per-turn model
/// SELECTION is roadmap — it needs a live route seam (swapping the
/// provider the driver resolves mid-session); this note shows what
/// today's boot pinned.
fn slash_model(app: &mut App) {
    app.mode = Mode::Input;
    app.transcript.note(format!(
        "định tuyến mô hình: {} (chọn model mỗi turn: cần seam route sống — roadmap)",
        app.status.model
    ));
}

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
    /// A tool call's result settled mid-turn: fill the turn's `nth`
    /// streamed tool block with `body_tail` in place (the driver's
    /// `TurnEvent::ToolResult`).
    ToolBody {
        /// The call's ordinal among the turn's tool calls.
        nth: usize,
        /// The bounded tail of the result's model-visible text.
        body_tail: String,
    },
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

    /// Force-mint a NEW durable conversation (the `/session` path).
    ///
    /// # Errors
    ///
    /// The backend refused the new session, human-readable.
    pub fn new_conversation(&self) -> Result<prax_contract::session::SessionId, String> {
        self.backend.new_conversation()
    }

    /// Compact one session through the backend's compactor seam (the
    /// `/compact` path).
    ///
    /// # Errors
    ///
    /// No compactor in this stack, or the compaction refused —
    /// human-readable.
    pub fn compact(&self, session: &prax_contract::session::SessionId) -> Result<String, String> {
        self.backend.compact_session(session)
    }

    /// The active permission mode name (the backend's truth — the
    /// status line seeds from it, `/mode` steps it).
    pub fn mode(&self) -> String {
        self.backend.mode()
    }

    /// Whether this backend's workspace is trusted this session — the
    /// `/mode` cycle's gate: an untrusted workspace is offered the
    /// ask-shape and plan only, never a mutation-allowing posture.
    #[must_use]
    pub fn is_trusted(&self) -> bool {
        self.backend.is_trusted()
    }

    /// The backend's own label — the boot's resolved route name. The
    /// status line's model slot re-seeds from it at attach, so the line
    /// shows what requests actually name (fx4-tui-fixes: the old seed
    /// came from `PRAX_LLM_MODEL` or a literal and could lie).
    #[must_use]
    pub fn label(&self) -> String {
        self.backend.label()
    }

    /// Switch the permission posture (the `/mode` path).
    ///
    /// # Errors
    ///
    /// The backend refused the switch (no live policy behind it, or an
    /// unknown mode name) — human-readable.
    pub fn set_mode(&self, mode: &str) -> Result<String, String> {
        self.backend.set_mode(mode)
    }

    /// Trust this workspace: persist the marker and lift the
    /// restricted posture (the `/trust` path).
    ///
    /// # Errors
    ///
    /// The backend refused — no workspace root, the marker write
    /// failed, or no live policy — human-readable.
    pub fn trust(&self) -> Result<String, String> {
        self.backend.trust_workspace()
    }

    /// Undo the session's most recent file mutation through the
    /// `builtin/rewind` tool's own invoke path (the `/rewind` path).
    ///
    /// # Errors
    ///
    /// The backend refused — no executor in the stack, nothing
    /// rewritable, or the tool refused — human-readable.
    pub fn rewind_latest(
        &self,
        session: &prax_contract::session::SessionId,
    ) -> Result<String, String> {
        self.backend.rewind_latest(session)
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
            backend.run_turn_streaming(&session, &request.text, &mut |item| {
                let _ = updates_for_sink.send(match item {
                    crate::backend::StreamEvent::Block(block) => TurnUpdate::Block(block),
                    crate::backend::StreamEvent::ToolBody { nth, body_tail } => {
                        TurnUpdate::ToolBody { nth, body_tail }
                    }
                });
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

/// The searchable text of one transcript block: its own message
/// text, or for a tool call the name, argument summary and body (the
/// scroll mode's `/pattern` search reads here; the renderer's match
/// count too).
pub(crate) fn block_search_text(block: &crate::blocks::Block) -> String {
    match block {
        crate::blocks::Block::User(text)
        | crate::blocks::Block::Assistant(text)
        | crate::blocks::Block::Thinking(text)
        | crate::blocks::Block::Note(text) => text.clone(),
        crate::blocks::Block::ToolCall {
            name,
            summary,
            body,
            ..
        } => format!("{name} {summary} {body}"),
    }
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
    /// The selected row of the slash menu's filtered list (in
    /// `SlashMenu`; an index into the filtered rows, not the table).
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
    /// INPUT AFFORDANCES (p0b-input-affordances): submitted prompts for
    /// Up/Down recall on the input line, newest last (in memory only; a
    /// persistent history file is roadmap).
    history: Vec<String>,
    /// Where history recall is browsing: `None` = the live draft.
    history_pos: Option<usize>,
    /// The final text already streamed in as its own Assistant block
    /// this turn (`run_turn_streaming`): `Done` then finalizes without
    /// appending the same text a second time.
    streamed_final: Option<String>,
    /// TRANSCRIPT SCROLL MODE (p2): the live search pattern typed
    /// after `/` in the scroll mode; `None` = not searching. The
    /// renderer highlights its matches and shows the count.
    pub search: Option<String>,
    /// The block index the last search jump landed on (`None` = none
    /// yet); the next Enter resumes AFTER it, wrapping at the end.
    search_hit: Option<usize>,
    /// TRANSCRIPT SCROLL MODE: the previous key was Esc (and no search
    /// is open) — one more Esc exits to Input. Any other key disarms.
    esc_pending: bool,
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
    /// The last settled turn's token usage, summed over its attempts
    /// (prompt + completion); `None` when the provider sent none.
    pub last_usage: Option<prax_contract::llm::TokenUsage>,
    /// The ACTIVE permission mode (the backend's posture — `permissive`
    /// on a TUI boot), seeded at attach and stepped by `/mode`; `None`
    /// until a backend is attached. This is the policy posture, not the
    /// UI's `Mode`.
    pub mode: Option<String>,
    /// The agent's task list (completed/total of the newest `todo`
    /// session event); `None` while the session never made a list.
    pub todo: Option<(usize, usize)>,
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
                last_usage: None,
                mode: None,
                todo: None,
            },
            quit: false,
            session: None,
            turns: None,
            queue: std::collections::VecDeque::new(),
            history: Vec::new(),
            history_pos: None,
            streamed_final: None,
            search: None,
            search_hit: None,
            esc_pending: false,
            render_cache: crate::render::RenderCache::new(),
        }
    }

    /// Wire the app to a turn worker. The status line seeds BOTH the
    /// mode and the model label from the backend's truth, so the first
    /// frame shows the real posture and the real route instead of the
    /// constructor's guesses.
    pub fn attach_turns(&mut self, link: TurnLink) {
        self.status.mode = Some(link.mode());
        self.status.model = link.label();
        self.turns = Some(link);
    }

    /// Seed the transcript with a reopened session's replayed blocks
    /// and continue the turn counter from the log: the next settled
    /// turn displays as `turns + 1`. Replayed tool blocks land
    /// collapsed (the same default a live stream uses).
    pub fn replay_history(&mut self, blocks: Vec<crate::blocks::Block>, turns: u64) {
        for block in blocks {
            match block {
                crate::blocks::Block::User(text) => self.transcript.user(text),
                crate::blocks::Block::Assistant(text) => self.transcript.assistant(text),
                crate::blocks::Block::Thinking(text) => self.transcript.thinking(text),
                crate::blocks::Block::Note(text) => self.transcript.note(text),
                crate::blocks::Block::ToolCall {
                    name,
                    summary,
                    body,
                    ..
                } => self.transcript.tool(name, summary, body),
            }
        }
        if turns > 0 {
            self.status.last_turn = Some((turns, 0));
        }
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
            TermEvent::Paste(text) => self.on_paste(&text),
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
                TurnUpdate::ToolBody { nth, body_tail } => {
                    self.fill_streamed_tool_body(nth, &body_tail);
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
                    self.status.last_usage = settled.usage;
                    self.status.todo = settled.todo;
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
        // no re-entrancy. The LIVE DRAFT survives the handoff
        // (fx4-tui-fixes: the old code submitted straight over it): it
        // is lifted out before the queued text takes the line and is
        // back the same frame. Judged against the alternatives —
        // restoring at settle-time would hide the user's typing for
        // the whole queued turn and risk clobbering whatever they typed
        // during it, and queueing the draft itself would SEND an
        // unfinished prompt — this ordering is the least surprising:
        // an unfinished draft is never sent, and it is never hidden.
        if self.mode == Mode::Input
            && let Some(text) = self.queue.pop_front()
        {
            let draft = std::mem::take(&mut self.input);
            let cursor = self.cursor;
            self.input = text;
            self.submit();
            if !draft.is_empty() {
                self.input = draft;
                self.cursor = cursor;
            }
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
                            // This write bypasses the `Transcript`
                            // insertion methods: sanitize here too, or
                            // a settled body could feed the terminal.
                            *body = crate::sanitize::sanitize_terminal_text(&tool.body);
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
        // TRANSCRIPT SCROLL MODE: any key other than Esc disarms the
        // Esc-Esc exit gesture.
        if !matches!(key, K::Esc) {
            self.esc_pending = false;
        }
        // INPUT AFFORDANCES (p0b-input-affordances): Up/Down on the
        // input line recall submitted prompts — that key range is this
        // task's; dispatched here so the match below stays the sibling's
        // slash-handler territory.
        if self.mode == Mode::Input && matches!(key, K::Named("up" | "down")) {
            return self.on_key_input_extra(&key);
        }
        // TRANSCRIPT SCROLL MODE (p2): its own key handler — search
        // entry, jumps, scrolling, the Esc-Esc exit (Ctrl+R enters; a
        // /scroll slash does the same).
        if self.mode == Mode::Transcript {
            return self.on_key_transcript(&key);
        }
        // THE SLASH MENU: its keys live in `on_key_slash_menu` (moved
        // out of the match below to keep it within clippy's line
        // budget); Ctrl+C/O stay with the globals there.
        if self.mode == Mode::SlashMenu && !matches!(key, K::Ctrl('c' | 'o')) {
            return self.on_key_slash_menu(&key);
        }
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
            // TRANSCRIPT SCROLL MODE (p2): Ctrl+R enters (a /scroll
            // slash does the same). Search entry and the scroll keys
            // are guarded on an OPEN search so k/j and `/` type into
            // the pattern while it is live.
            (Mode::Input, K::Ctrl('r' | 'R')) => {
                self.mode = Mode::Transcript;
                self.search = None;
                self.search_hit = None;
            }
            (Mode::Input, K::Esc) => {
                // Esc-Esc here does nothing new: the first Esc clears
                // the line, the second meets an empty line — no second
                // binding in Input (Transcript mode owns the gesture).
                self.input.clear();
                self.cursor = 0;
                self.history_pos = None; // editing leaves history browsing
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
                self.insert_at_cursor(c);
            }
            // MULTI-LINE INPUT (p2): Shift+Enter inserts a newline —
            // Enter still submits, the box grows one row per line.
            (Mode::Input | Mode::Working, K::ShiftEnter) => {
                self.insert_at_cursor('\n');
            }
            (Mode::Input | Mode::Working, K::Backspace) => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    let mut chars: Vec<char> = self.input.chars().collect();
                    if self.cursor < chars.len() {
                        chars.remove(self.cursor);
                    }
                    self.input = chars.into_iter().collect();
                    self.history_pos = None; // editing leaves history browsing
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

    // ----- INPUT AFFORDANCES (p0b-input-affordances) -----
    //
    // The key arms this task adds live in `on_key_input_extra` (only
    // Up/Down in `Input` are dispatched there — the sibling's slash
    // handler keeps its keys inside the main match), plus the paste
    // handler and the history they browse.

    /// Insert one char at the cursor — CHAR indices, not bytes (the
    /// ledger note on the old Char arm: Vietnamese input corrupted the
    /// line after the first multibyte char).
    fn insert_at_cursor(&mut self, c: char) {
        let mut chars: Vec<char> = self.input.chars().collect();
        chars.insert(self.cursor.min(chars.len()), c);
        self.input = chars.into_iter().collect();
        self.cursor += 1;
        self.history_pos = None; // editing leaves history browsing
    }

    /// The slash menu's filter: the input text after its leading `/`.
    fn slash_filter(&self) -> &str {
        self.input.strip_prefix('/').unwrap_or(&self.input)
    }

    /// Clamp the selected row into the filtered menu — a narrowed
    /// filter can strand the selection past the list's new end.
    fn clamp_slash_selection(&mut self) {
        let last = filtered_slash_rows(self.slash_filter())
            .len()
            .saturating_sub(1);
        self.slash_selected = self.slash_selected.min(last);
    }

    /// The slash menu's keys: characters and Backspace edit the filter
    /// shown in the input box, Up/Down move within the filtered rows,
    /// Enter runs the chosen row, Esc leaves the menu.
    fn on_key_slash_menu(&mut self, key: &crate::events::KeyEvent) {
        use crate::events::KeyEvent as K;
        match key {
            K::Named("up") => {
                let last = filtered_slash_rows(self.slash_filter())
                    .len()
                    .saturating_sub(1);
                self.slash_selected = self.slash_selected.min(last).saturating_sub(1);
            }
            K::Named("down") => {
                let last = filtered_slash_rows(self.slash_filter())
                    .len()
                    .saturating_sub(1);
                self.slash_selected = self.slash_selected.min(last).saturating_add(1).min(last);
            }
            // TYPE-TO-FILTER: Enter runs the row the filter names
            // exactly, else the selected row of the filtered list — a
            // list nothing matches runs nothing.
            K::Enter => {
                let chosen = {
                    let filter = self.slash_filter();
                    SLASH_COMMANDS
                        .iter()
                        .position(|(name, _, _)| name.to_lowercase() == filter)
                        .or_else(|| {
                            let rows = filtered_slash_rows(filter);
                            let last = rows.len().saturating_sub(1);
                            rows.get(self.slash_selected.min(last)).copied()
                        })
                };
                if let Some(row) = chosen {
                    let (name, _, _) = SLASH_COMMANDS[row];
                    self.input = format!("/{name}");
                    self.mode = Mode::Input;
                    self.submit();
                }
            }
            K::Esc => {
                self.mode = Mode::Input;
                self.input.clear();
                self.cursor = 0;
            }
            K::Char(c) => {
                self.input.push(*c);
                self.cursor = self.input.chars().count();
                self.clamp_slash_selection();
            }
            K::Backspace => {
                self.input.pop();
                if self.input.is_empty() {
                    // The `/` itself is gone: leave the menu, `/` removed.
                    self.mode = Mode::Input;
                    self.cursor = 0;
                } else {
                    self.cursor = self.cursor.saturating_sub(1);
                    self.clamp_slash_selection();
                }
            }
            _ => {}
        }
    }

    /// `/pattern` + Enter in the scroll mode: jump to the next block
    /// whose text carries the pattern (reading order, wrapping past
    /// the newest) and scroll so that block sits at the bottom of the
    /// viewport. The scroll math reads the renderer's row cache; with
    /// a stale cache (nothing drawn yet) the hit is still recorded and
    /// the scroll follows on the next jump after a draw.
    fn search_next(&mut self) {
        let Some(pattern) = self.search.clone() else {
            return;
        };
        if pattern.is_empty() {
            return;
        }
        let total = self.transcript.blocks.len();
        let from = self.search_hit.map_or(0, |hit| hit + 1).min(total);
        let hit = (from..total)
            .chain(0..from)
            .find(|&index| block_search_text(&self.transcript.blocks[index]).contains(&pattern));
        let Some(hit) = hit else {
            return;
        };
        self.search_hit = Some(hit);
        self.scroll_to_block(hit);
    }

    /// Scroll (rows-from-bottom) so `block`'s last cached row is the
    /// bottom-most visible one: the offset is every visual row AFTER
    /// it. No-op while the row cache is stale against the transcript.
    fn scroll_to_block(&mut self, block: usize) {
        let cache = &self.render_cache;
        if cache.block_count() != self.transcript.blocks.len() {
            return;
        }
        let after = cache.total_rows().saturating_sub(cache.rows_through(block));
        self.transcript.scroll = u16::try_from(after).unwrap_or(u16::MAX);
    }

    /// TOOLRESULT STREAM (p2): fill the turn's `nth` streamed tool
    /// block with its settled result tail — the driver's
    /// `TurnEvent::ToolResult`, landed mid-turn. The nth call pairs
    /// with the nth tool block streamed since the user block that
    /// opened the turn (the same bracket `fill_settled_tool_bodies`
    /// stops at); a block that already carries a body stays alone.
    fn fill_streamed_tool_body(&mut self, nth: usize, body_tail: &str) {
        let mut turn_calls: Vec<usize> = Vec::new();
        for (index, block) in self.transcript.blocks.iter().enumerate() {
            match block {
                crate::blocks::Block::User(_) => turn_calls.clear(),
                crate::blocks::Block::ToolCall { .. } => turn_calls.push(index),
                _ => {}
            }
        }
        let Some(&at) = turn_calls.get(nth) else {
            return;
        };
        if let crate::blocks::Block::ToolCall { body, .. } = &mut self.transcript.blocks[at]
            && body.is_empty()
        {
            // Same gate as the `Transcript` insertion methods: the
            // driver's streamed tail bypasses them.
            *body = crate::sanitize::sanitize_terminal_text(body_tail);
        }
    }

    /// INPUT AFFORDANCES: the key arms this task owns — prompt-history
    /// recall on the input line.
    /// The scroll mode's keys: search entry, jumps, scrolling and the
    /// Esc-Esc exit. Search typing is guarded on an OPEN search so k/j
    /// and `/` type into the pattern while it is live; Ctrl+C and
    /// Ctrl+O keep their global meaning.
    fn on_key_transcript(&mut self, key: &crate::events::KeyEvent) {
        use crate::events::KeyEvent as K;
        match key {
            K::Ctrl('c') => self.quit = true,
            K::Ctrl('o') => self.transcript.toggle_last_tool(),
            K::Char('k') | K::Named("up") if self.search.is_none() => {
                self.transcript.scroll_up();
            }
            K::Char('j') | K::Named("down") if self.search.is_none() => {
                self.transcript.scroll_down();
            }
            K::Char('/') if self.search.is_none() => {
                self.search = Some(String::new());
                self.search_hit = None;
            }
            K::Char(c) => {
                // The pattern renders into the input box every frame:
                // no control character may enter it (keystroke-typed
                // chars are single events and cannot carry ESC).
                if let Some(pattern) = &mut self.search
                    && !c.is_control()
                {
                    pattern.push(*c);
                }
            }
            K::Backspace => {
                if let Some(pattern) = &mut self.search
                    && pattern.pop().is_none()
                {
                    self.search = None;
                }
            }
            K::Enter => self.search_next(),
            K::Esc => {
                // Esc-Esc exits: the first Esc drops an open search (or
                // arms the gesture), the second returns to Input.
                if self.search.take().is_none() {
                    if self.esc_pending {
                        self.mode = Mode::Input;
                        self.esc_pending = false;
                    } else {
                        self.esc_pending = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn on_key_input_extra(&mut self, key: &crate::events::KeyEvent) {
        use crate::events::KeyEvent as K;
        match key {
            K::Named("up") => self.recall_older(),
            K::Named("down") => self.recall_newer(),
            _ => {}
        }
    }

    /// Load the previous (older) submitted prompt; saturates at the
    /// oldest and does nothing on an empty history.
    fn recall_older(&mut self) {
        let target = match self.history_pos {
            None => self.history.len().checked_sub(1),
            Some(pos) => pos.checked_sub(1),
        };
        let Some(target) = target else { return };
        self.history_pos = Some(target);
        self.input = self.history[target].clone();
        self.cursor = self.input.chars().count();
    }

    /// Load the next (newer) submitted prompt; past the newest returns
    /// to the (empty) draft; already on the draft does nothing — a
    /// typed draft is never clobbered.
    fn recall_newer(&mut self) {
        let Some(pos) = self.history_pos else { return };
        let Some(entry) = self.history.get(pos + 1) else {
            // Past the newest entry: back to the live draft (empty).
            self.history_pos = None;
            self.input.clear();
            self.cursor = 0;
            return;
        };
        self.history_pos = Some(pos + 1);
        self.input = entry.clone();
        self.cursor = self.input.chars().count();
    }

    /// INPUT AFFORDANCES: bracketed paste into the single-line input —
    /// newlines flatten to spaces (`str::lines` swallows `\r\n` too).
    /// Chosen over a synthetic "(dán N dòng)" marker: every pasted
    /// character stays visible and editable, and nothing the user never
    /// typed gets submitted.
    fn on_paste(&mut self, text: &str) {
        if !matches!(self.mode, Mode::Input | Mode::Working) {
            return;
        }
        // IMAGE PASTE (p2): binary image pastes (PNG/JPEG magic
        // bytes) and base64 data-URL images collapse to the
        // placeholder token instead of mangled bytes — nothing is
        // silently lost, the note rides the prompt.
        let is_image = text.starts_with("\u{89}PNG")
            || text.starts_with("\u{FF}\u{D8}\u{FF}")
            || (text.starts_with("data:image/") && text.contains(";base64,"));
        let flat = if is_image {
            IMAGE_PASTE_PLACEHOLDER.to_owned()
        } else {
            // SANITIZE AT INSERTION: the input line renders every
            // frame, so the gate fires here, not only when the text is
            // later echoed into the transcript. Whole sequences go
            // before the newline flattening, so nothing can split one.
            crate::sanitize::sanitize_terminal_text(text)
                .lines()
                .collect::<Vec<_>>()
                .join(" ")
        };
        if flat.is_empty() {
            return;
        }
        let mut chars: Vec<char> = self.input.chars().collect();
        let at = self.cursor.min(chars.len());
        let pasted = flat.chars().count();
        chars.splice(at..at, flat.chars());
        self.input = chars.into_iter().collect();
        self.cursor = at + pasted;
        self.history_pos = None; // editing leaves history browsing
    }

    fn submit(&mut self) {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        // MULTI-LINE INPUT (p2): a line ending in a backslash joins
        // the next line on submit (shell continuation) — the joined
        // text is what is sent, recorded, and shown.
        let text = text.replace("\\\n", "");
        // The dispatch IS the table: a known command runs its action,
        // an unknown `/...` is a note, anything else is a prompt.
        if let Some(name) = text.strip_prefix('/')
            && let Some((_, _, action)) = SLASH_COMMANDS.iter().find(|(known, _, _)| *known == name)
        {
            action(self);
            return;
        }
        if text.starts_with('/') {
            self.transcript.note(format!("lệnh không biết: {text}"));
            self.mode = Mode::Input;
            return;
        }
        // A real prompt (slash commands returned above): record it for
        // Up/Down recall, then hand it to the worker and show the
        // spinner — this key handler returns immediately, so frames
        // keep drawing. The session id comes from the backend: the
        // worker mints one when the app has none cached.
        self.history.push(text.clone());
        self.history_pos = None;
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
            sink: &mut (dyn FnMut(crate::backend::StreamEvent) + Send),
        ) -> Result<crate::backend::TurnOutcome, String> {
            for summary in ["pwd", "ls"] {
                sink(crate::backend::StreamEvent::Block(
                    crate::blocks::Block::ToolCall {
                        name: "builtin/run".to_owned(),
                        summary: summary.to_owned(),
                        body: String::new(),
                        expanded: false,
                    },
                ));
            }
            Ok(crate::backend::TurnOutcome {
                final_text: "done".to_owned(),
                steps: 3,
                usage: None,
                todo: None,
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

    // ---------- INPUT AFFORDANCES (p0b-input-affordances) ----------

    /// Up/Down on the input line cycle through SUBMITTED prompts: Up
    /// walks newest → oldest, Down walks back and past the newest
    /// returns to the empty draft. Red on old code: Input-mode Up/Down
    /// fell to `_ => {}`.
    #[test]
    fn up_down_recall_submitted_prompts() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        for text in ["a", "b"] {
            for c in text.chars() {
                app.on_event(TermEvent::Key(K::Char(c)));
            }
            app.on_event(TermEvent::Key(K::Enter));
            assert_eq!(app.mode, Mode::Input, "no worker: submit settles at once");
        }

        app.on_event(TermEvent::Key(K::Named("up")));
        assert_eq!(app.input, "b", "Up recalls the newest submitted prompt");
        app.on_event(TermEvent::Key(K::Named("up")));
        assert_eq!(app.input, "a", "Up again recalls the older prompt");
        app.on_event(TermEvent::Key(K::Named("down")));
        assert_eq!(app.input, "b", "Down walks back toward the newest");
        app.on_event(TermEvent::Key(K::Named("down")));
        assert!(
            app.input.is_empty(),
            "Down past the newest returns to the empty draft"
        );
    }

    /// Only real prompts enter the history: slash commands and empty
    /// lines do not, and editing a recalled entry returns to the live
    /// draft so a following Down cannot clobber the typed characters.
    #[test]
    fn history_skips_slash_and_edits_return_to_the_draft() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());

        // No history yet: Up does nothing.
        app.on_event(TermEvent::Key(K::Named("up")));
        assert!(app.input.is_empty(), "Up with empty history does nothing");

        // A slash command is submitted but is not a prompt.
        app.on_event(TermEvent::Key(K::Char('/')));
        assert_eq!(app.mode, Mode::SlashMenu, "the empty line opened the menu");
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.mode, Mode::Help, "the menu picked /help");
        app.on_event(TermEvent::Key(K::Char('?')));
        assert_eq!(app.mode, Mode::Input, "help closed");
        app.on_event(TermEvent::Key(K::Named("up")));
        assert!(app.input.is_empty(), "the slash command was not recorded");

        // One real prompt, then edit the recalled entry.
        app.on_event(TermEvent::Key(K::Char('x')));
        app.on_event(TermEvent::Key(K::Enter));
        app.on_event(TermEvent::Key(K::Named("up")));
        assert_eq!(app.input, "x", "the prompt was recorded");
        app.on_event(TermEvent::Key(K::Char('y')));
        assert_eq!(app.input, "xy", "typing edits the recalled entry");
        app.on_event(TermEvent::Key(K::Named("down")));
        assert_eq!(app.input, "xy", "Down on an edited draft keeps the draft");
        app.on_event(TermEvent::Key(K::Named("up")));
        assert_eq!(app.input, "x", "Up recalls again from the newest");
    }

    /// The slash menu takes typed characters as a prefix filter shown
    /// in the input box, and Enter runs the filtered selection —
    /// Claude-Code muscle memory types `/compact` + Enter. Red on old
    /// code: the characters fell through (`_ => {}`) and Enter ran the
    /// FIRST row (/help) whatever was typed.
    #[test]
    fn slash_menu_typing_filters_and_enter_runs_the_filtered_command() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("sẽ bị xoá");
        app.on_event(TermEvent::Key(K::Char('/')));
        for c in "clear".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        assert_eq!(app.mode, Mode::SlashMenu, "still in the menu while typing");
        assert_eq!(app.input, "/clear", "the typed characters are the filter");
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.mode, Mode::Input, "the command ran");
        assert!(
            app.transcript.blocks.is_empty(),
            "/clear ran, not /help: {:?}",
            app.transcript.blocks
        );

        // The filter is case-insensitive: /CO runs /compact, whose
        // no-session note lands.
        app.transcript.note("đánh dấu");
        app.on_event(TermEvent::Key(K::Char('/')));
        for c in "CO".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        app.on_event(TermEvent::Key(K::Enter));
        assert!(
            app.transcript.blocks.iter().any(|b| matches!(
                b,
                crate::blocks::Block::Note(t) if t.contains("chưa có phiên để nén")
            )),
            "/CO ran /compact: {:?}",
            app.transcript.blocks
        );
    }

    /// Enter runs the SELECTED row of the filtered list — not always
    /// the first — and narrowing the filter clamps the selection into
    /// the shrunken list. Red on old code: Enter ran row 0 regardless.
    #[test]
    fn slash_menu_enter_runs_the_selected_row_of_the_filter() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('/')));
        app.on_event(TermEvent::Key(K::Char('t')));
        assert_eq!(app.input, "/t");
        // `/t` filters to /theme and /trust; Down moves to the second
        // filtered row, and Enter runs it (the no-worker note).
        app.on_event(TermEvent::Key(K::Named("down")));
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.mode, Mode::Input);
        assert!(
            app.transcript.blocks.iter().any(|b| matches!(
                b,
                crate::blocks::Block::Note(t) if t.contains("turn worker")
            )),
            "the second filtered row (/trust) ran: {:?}",
            app.transcript.blocks
        );

        // Narrowing to a single row: /the runs /theme (the theme
        // toggles dark → warm).
        app.on_event(TermEvent::Key(K::Char('/')));
        for c in "the".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.theme_name, "warm", "the only /the row (/theme) ran");
    }

    /// A filter nothing matches offers no rows and Enter is inert;
    /// Backspace edits the filter, and popping the `/` returns to
    /// Input; Esc leaves the menu and clears the filter. Red on old
    /// code: Enter always ran /help and characters never accumulated.
    #[test]
    fn slash_menu_unknown_filter_backspace_and_esc_exit() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('/')));
        for c in "zzz".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        assert_eq!(app.input, "/zzz");
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(
            app.mode,
            Mode::SlashMenu,
            "an empty filtered list runs nothing"
        );
        assert!(app.transcript.blocks.is_empty(), "no command, no note");

        // Backspace edits the filter char by char.
        app.on_event(TermEvent::Key(K::Backspace));
        assert_eq!(app.input, "/zz", "backspace erased one filter char");
        assert_eq!(app.mode, Mode::SlashMenu);
        for _ in 0..2 {
            app.on_event(TermEvent::Key(K::Backspace));
        }
        assert_eq!(app.input, "/");
        assert_eq!(app.mode, Mode::SlashMenu);
        // Popping the `/` itself returns to Input, `/` removed.
        app.on_event(TermEvent::Key(K::Backspace));
        assert_eq!(app.mode, Mode::Input, "popping the `/` leaves the menu");
        assert!(app.input.is_empty(), "the `/` is gone");

        // Esc leaves the menu and clears the filter.
        app.on_event(TermEvent::Key(K::Char('/')));
        app.on_event(TermEvent::Key(K::Char('c')));
        app.on_event(TermEvent::Key(K::Esc));
        assert_eq!(app.mode, Mode::Input);
        assert!(app.input.is_empty(), "Esc cleared the filter");
    }

    /// Bracketed paste lands in the input with newlines flattened to
    /// spaces (the input is single-line); the cursor follows the pasted
    /// text. Chosen over a synthetic "(dán N dòng)" marker: every
    /// pasted character stays visible and editable, and nothing the
    /// user never typed gets submitted.
    #[test]
    fn bracketed_paste_flattens_newlines_into_the_input() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('h')));
        app.on_event(TermEvent::Paste("ello\nworld\r\n!".to_owned()));
        assert_eq!(app.input, "hello world !", "newlines flattened to spaces");
        assert_eq!(app.cursor, 13, "cursor after the pasted text");

        // An empty paste changes nothing.
        app.on_event(TermEvent::Paste(String::new()));
        assert_eq!(app.input, "hello world !", "empty paste is a no-op");

        // Paste composes the next prompt while a turn runs, like typing.
        app.mode = Mode::Working;
        app.on_event(TermEvent::Paste("\nmột\n".to_owned()));
        assert_eq!(app.input, "hello world ! một", "paste works while Working");
    }

    /// MULTI-LINE INPUT (p2): a line ending in a backslash joins the
    /// next line on submit (shell continuation). Red on old code: the
    /// raw `a\<newline>b` went out verbatim.
    #[test]
    fn backslash_continuation_joins_lines_on_submit() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.input = "a\\\nb".to_owned();
        app.cursor = app.input.chars().count();
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.mode, Mode::Input, "no worker: submit settles at once");
        let Some(crate::blocks::Block::User(text)) = app.transcript.blocks.first() else {
            panic!("the prompt landed as a user block");
        };
        assert_eq!(
            text, "ab",
            "the backslash-newline joined on submit: {text:?}"
        );
    }

    /// IMAGE PASTE (p2): a bracketed paste carrying PNG magic bytes (or
    /// a base64 data-URL image prefix) inserts the visible placeholder
    /// token instead of the binary, and the token rides the submitted
    /// prompt so the attachment is honestly noted (full multimodal send
    /// is roadmap). Red on old code: the bytes were flattened into the
    /// line verbatim.
    #[test]
    fn image_paste_inserts_the_attachment_placeholder() {
        let placeholder = "[ảnh đính kèm]";

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Paste("\u{89}PNG\r\n\u{1A}\nbinary".to_owned()));
        assert_eq!(app.input, placeholder, "PNG magic became the placeholder");
        assert_eq!(
            app.cursor,
            placeholder.chars().count(),
            "cursor after the token"
        );

        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Paste("data:image/jpeg;base64,AAAA".to_owned()));
        assert_eq!(
            app.input, placeholder,
            "a data-URL image became the placeholder"
        );

        // A text paste still lands verbatim.
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Paste("plain text".to_owned()));
        assert_eq!(app.input, "plain text", "text paste unchanged");

        // The submitted prompt carries the note (no worker: the user
        // block is the record).
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Paste("\u{89}PNG".to_owned()));
        app.on_event(TermEvent::Key(K::Enter));
        let Some(crate::blocks::Block::User(text)) = app.transcript.blocks.first() else {
            panic!("the prompt landed as a user block");
        };
        assert!(
            text.contains(placeholder),
            "the attachment note rides the prompt: {text:?}"
        );
    }

    /// MULTI-LINE INPUT (p2): Shift+Enter inserts a newline, Enter
    /// submits BOTH lines. Red on old code: no `ShiftEnter` key existed
    /// (compile-fails on HEAD).
    #[test]
    fn shift_enter_newline_submit_sends_both_lines() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.on_event(TermEvent::Key(K::Char('m')));
        app.on_event(TermEvent::Key(K::ShiftEnter));
        app.on_event(TermEvent::Key(K::Char('t')));
        assert_eq!(app.input, "m\nt", "Shift+Enter inserted the newline");
        assert_eq!(app.cursor, 3, "the cursor follows into the second line");
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.mode, Mode::Input, "no worker: submit settles at once");
        let Some(crate::blocks::Block::User(text)) = app.transcript.blocks.first() else {
            panic!("the prompt landed as a user block");
        };
        assert_eq!(text, "m\nt", "submit sends both lines: {text:?}");
    }

    /// TRANSCRIPT SCROLL MODE (p2): Ctrl+R enters, k scrolls past the
    /// visible window, `/pattern` + Enter jumps match to match, Esc
    /// drops the search, Esc-Esc returns to Input, and Esc-Esc in
    /// Input does nothing new. Red on old code: no Transcript mode
    /// existed (compile-fails on HEAD).
    #[test]
    fn scroll_mode_scrolls_searches_and_esc_esc_exits() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        for i in 0..40 {
            app.transcript.note(format!("dòng {i}"));
        }
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| crate::render::draw(f, &mut app))
            .expect("draw");

        app.on_event(TermEvent::Key(K::Ctrl('r')));
        assert_eq!(app.mode, Mode::Transcript, "Ctrl+R enters scroll mode");
        assert!(app.input.is_empty(), "nothing lands in the input line");
        for _ in 0..10 {
            app.on_event(TermEvent::Key(K::Char('k')));
        }
        assert_eq!(
            app.transcript.scroll, 30,
            "k scrolls past the visible window (3 rows a step)"
        );

        app.on_event(TermEvent::Key(K::Char('/')));
        for c in "dòng 3".chars() {
            app.on_event(TermEvent::Key(K::Char(c)));
        }
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.search_hit, Some(3), "the first /dòng 3 hit is block 3");
        assert_eq!(
            app.transcript.scroll, 72,
            "the hit block pins at the viewport bottom (80 rows total, 8 before block 3)"
        );
        app.on_event(TermEvent::Key(K::Enter));
        assert_eq!(app.search_hit, Some(30), "Enter jumps to the next hit");

        app.on_event(TermEvent::Key(K::Esc));
        assert_eq!(app.search, None, "the first Esc drops the search");
        app.on_event(TermEvent::Key(K::Esc));
        assert_eq!(app.mode, Mode::Transcript, "the second Esc only arms");
        app.on_event(TermEvent::Key(K::Esc));
        assert_eq!(app.mode, Mode::Input, "Esc-Esc returns to Input");

        // Esc-Esc in Input does nothing new: clear once, then nothing.
        app.input = "còn".to_owned();
        app.on_event(TermEvent::Key(K::Esc));
        assert!(app.input.is_empty(), "the first Esc clears the line");
        app.on_event(TermEvent::Key(K::Esc));
        assert_eq!(app.mode, Mode::Input, "the second Esc is no new binding");
    }

    /// TOOLRESULT STREAM (p2): the driver's `TurnEvent::ToolResult`
    /// lands as a `ToolBody` update and fills the streamed tool block
    /// IN PLACE, before Done — the settled outcome here carries NO
    /// tools, so the body can only have come from the mid-turn event.
    /// Red on old code: the stream carried blocks only (`ToolResult` was
    /// dropped; bodies arrived, if ever, with Done).
    struct MidTurnResultBackend;

    impl ChatBackend for MidTurnResultBackend {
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
            sink: &mut (dyn FnMut(crate::backend::StreamEvent) + Send),
        ) -> Result<crate::backend::TurnOutcome, String> {
            sink(crate::backend::StreamEvent::Block(
                crate::blocks::Block::ToolCall {
                    name: "builtin/run".to_owned(),
                    summary: "pwd".to_owned(),
                    body: String::new(),
                    expanded: false,
                },
            ));
            sink(crate::backend::StreamEvent::ToolBody {
                nth: 0,
                body_tail: "MID-TURN-BODY".to_owned(),
            });
            Ok(crate::backend::TurnOutcome {
                final_text: "done".to_owned(),
                steps: 1,
                usage: None,
                todo: None,
                tools: Vec::new(),
            })
        }

        fn cancel(&self) {}

        fn label(&self) -> String {
            "scripted".to_owned()
        }
    }

    #[test]
    fn tool_result_stream_fills_the_block_before_done() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        let (link, mut join) = TurnWorker::spawn(std::sync::Arc::new(MidTurnResultBackend)).split();
        app.attach_turns(link);
        app.on_event(TermEvent::Key(K::Char('g')));
        app.on_event(TermEvent::Key(K::Enter));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.mode != Mode::Input && std::time::Instant::now() < deadline {
            app.on_event(TermEvent::Tick);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        app.turns = None;
        join.join();

        assert_eq!(app.mode, Mode::Input, "the turn settled");
        let Some(crate::blocks::Block::ToolCall { body, .. }) = app
            .transcript
            .blocks
            .iter()
            .find(|block| matches!(block, crate::blocks::Block::ToolCall { .. }))
        else {
            panic!("the streamed tool block exists");
        };
        assert_eq!(
            body, "MID-TURN-BODY",
            "the mid-turn ToolBody filled the streamed block"
        );
    }

    /// The wheel's `TermEvents` (what a captured mouse event maps to)
    /// scroll the transcript in EVERY mode — the transcript stays
    /// viewable while idle, working, or in the help dialog. Pins the
    /// app-side contract the `RawModeGuard` mouse capture feeds; the
    /// capture itself is terminal-only and exercised by hand.
    #[test]
    fn wheel_scroll_events_reach_the_transcript_in_any_mode() {
        let mut app = App::new("prax".to_owned(), "glm".to_owned());
        app.transcript.note("một");

        app.on_event(TermEvent::ScrollUp);
        assert_eq!(app.transcript.scroll, 3, "wheel up while idle");
        app.on_event(TermEvent::ScrollDown);
        assert_eq!(app.transcript.scroll, 0, "wheel down while idle");

        app.mode = Mode::Working;
        app.on_event(TermEvent::ScrollUp);
        assert_eq!(app.transcript.scroll, 3, "wheel up while working");

        app.mode = Mode::Help;
        app.on_event(TermEvent::ScrollUp);
        assert_eq!(app.transcript.scroll, 6, "wheel up in the help dialog");
        app.on_event(TermEvent::ScrollDown);
        assert_eq!(app.transcript.scroll, 3, "wheel down in the help dialog");
    }
}

// ---------- WORKSPACE TRUST (pd6-trust) ----------

/// A backend that tracks its trusted state, seeded to the restricted
/// boot posture — the shape the real `LocalBackend` presents before
/// `/trust`.
#[cfg(test)]
struct TrustBackend(std::sync::Mutex<bool>);

#[cfg(test)]
impl ChatBackend for TrustBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(prax_contract::session::SessionId(uuid::Uuid::new_v4()))
    }

    fn run_turn(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        _sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<crate::backend::TurnOutcome, String> {
        unreachable!("no turn is driven here")
    }

    fn cancel(&self) {}

    fn label(&self) -> String {
        "scripted".to_owned()
    }

    fn mode(&self) -> String {
        if *self.0.lock().expect("trust lock poisoned") {
            "default".to_owned()
        } else {
            "chưa tin cậy".to_owned()
        }
    }

    fn trust_workspace(&self) -> Result<String, String> {
        *self.0.lock().expect("trust lock poisoned") = true;
        Ok("đã tin cậy workspace này — chế độ quyền: default".to_owned())
    }
}

/// RED (pd6-trust): the table had no /trust — an untrusted workspace
/// could not be trusted from the shell, and the restricted label
/// ("chưa tin cậy") never left the status line. Through the REAL menu
/// path, /trust (the appended last row) calls the backend's trust seam,
/// the confirmation lands as a note, and the status line re-seeds from
/// the backend's lifted posture.
#[test]
fn slash_trust_lifts_the_restricted_posture() {
    use crate::events::KeyEvent as K;
    use crate::events::TermEvent;
    use std::sync::Arc;

    let backend = Arc::new(TrustBackend(std::sync::Mutex::new(false)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    // A typed binding does the unsizing (the workspace's known
    // `Arc::clone(..) as ..` cast trap).
    let worker_backend: Arc<dyn ChatBackend> = Arc::<TrustBackend>::clone(&backend);
    let (link, mut join) = TurnWorker::spawn(worker_backend).split();
    app.attach_turns(link);
    assert_eq!(
        app.status.mode.as_deref(),
        Some("chưa tin cậy"),
        "the restricted boot label seeds the status line"
    );

    // `/` opens the menu, Downs to the bottom select /trust (the
    // appended last row), Enter submits it.
    app.on_event(TermEvent::Key(K::Char('/')));
    for _ in 0..SLASH_COMMANDS.len() - 1 {
        app.on_event(TermEvent::Key(K::Named("down")));
    }
    app.on_event(TermEvent::Key(K::Enter));

    assert_eq!(app.mode, Mode::Input, "the command leaves Input mode");
    assert_eq!(
        app.status.mode.as_deref(),
        Some("default"),
        "the status line re-seeds from the backend's lifted posture"
    );
    assert!(
        app.transcript.blocks.iter().any(|block| matches!(
            block,
            crate::blocks::Block::Note(note) if note.contains("tin cậy")
        )),
        "the confirmation lands as a note: {:?}",
        app.transcript.blocks
    );
    assert!(
        *backend.0.lock().expect("trust lock poisoned"),
        "the backend's trust seam ran"
    );
    app.turns = None;
    join.join();
}

/// fx4-tui-fixes (LOW): the status line's model label was the
/// constructor's guess (the `PRAX_LLM_MODEL` seed or a bare literal)
/// and could lie about the route the boot actually resolved.
/// Attaching a backend re-seeds the label from the backend's own
/// truth — the same move the mode slot already makes. Red on old
/// code: the label stayed the constructor's "glm" although the
/// backend labels itself "scripted".
#[test]
fn attaching_seeds_the_status_model_from_the_backend_label() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let worker_backend: std::sync::Arc<dyn ChatBackend> =
        std::sync::Arc::<TrustBackend>::new(TrustBackend(std::sync::Mutex::new(true)));
    let (link, mut join) = TurnWorker::spawn(worker_backend).split();
    app.attach_turns(link);
    assert_eq!(
        app.status.model, "scripted",
        "the status line carries the backend's label, not the seed"
    );
    app.turns = None;
    join.join();
}

// ---------- /mode vs the trust ceiling (fx4-tui-fixes, fx1) ----------

/// RED (fx4-tui-fixes, rewritten by fx1-honest-offer): `/mode`'s help
/// row once advertised a cycle the seam does not always honor — while
/// the workspace is untrusted the command does not cycle at all, so
/// the row must say the trust requirement out loud. The behavior side
/// (no presses move the posture until `/trust`; the full cycle after)
/// is pinned on a REAL booted composition in
/// `backend::trust_tests::the_mode_path_stays_inside_the_trust_
/// ceiling_until_trust`; this pins the advertised offer to the honest
/// one. Red on old code: the row named the cycle without any trust
/// caveat.
#[test]
fn the_mode_help_row_names_the_trust_requirement() {
    let (_, description, _) = SLASH_COMMANDS
        .iter()
        .find(|(name, _, _)| *name == "mode")
        .expect("the /mode row stays in the table");
    assert!(
        description.contains("/trust"),
        "the help row names the trust requirement: {description}"
    );
    assert!(
        description.contains("default") && description.contains("accept-edits"),
        "the help row still advertises the trusted cycle: {description}"
    );
}
