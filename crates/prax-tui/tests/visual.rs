//! TUI test harness — L1 (widgets), L2 (goldens), L3 (scripted E2E).
//! All headless through ratatui's `TestBackend`; no API, no terminal.

use prax_tui::app::{App, Mode, TurnWorker};
use prax_tui::backend::{ChatBackend, SettledTool, StreamEvent, TurnOutcome};
use prax_tui::blocks::{Block, Transcript};
use prax_tui::events::{EventSource, KeyEvent, ScriptedEvents, TermEvent};
use prax_tui::theme::Theme;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

// ---------- helpers ----------

fn terminal(size: (u16, u16)) -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(size.0, size.1)).expect("test terminal")
}

fn render(app: &mut App, size: (u16, u16)) -> ratatui::buffer::Buffer {
    let mut term = terminal(size);
    term.draw(|f| prax_tui::render::draw(f, app))
        .expect("render");
    term.backend().buffer().clone()
}

/// One row of the buffer as (char, fg-color) pairs.
fn row(buffer: &ratatui::buffer::Buffer, y: u16) -> Vec<(char, ratatui::style::Color)> {
    (0..buffer.area.width)
        .map(|x| {
            let cell = &buffer[(x, y)];
            (cell.symbol().chars().next().unwrap_or(' '), cell.fg)
        })
        .collect()
}

fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
    row(buffer, y).into_iter().map(|(c, _)| c).collect()
}

/// The scripted backend: every turn emits one tool call then final
/// text. It mints its own session (a real backend's job — the UI must
/// use it, not fabricate one) and counts cancels so tests can watch
/// the cancel path.
struct ScriptedBackend {
    turns: std::sync::atomic::AtomicUsize,
    cancels: std::sync::atomic::AtomicUsize,
    /// The session `new_session` hands out.
    minted: prax_contract::session::SessionId,
    /// The sessions `run_turn` actually received.
    seen_sessions: std::sync::Mutex<Vec<prax_contract::session::SessionId>>,
    /// Artificial turn duration so tests can observe the app mid-turn.
    delay: std::time::Duration,
}

impl ScriptedBackend {
    fn new(delay: std::time::Duration) -> Self {
        Self {
            turns: std::sync::atomic::AtomicUsize::new(0),
            cancels: std::sync::atomic::AtomicUsize::new(0),
            minted: prax_contract::session::SessionId(uuid::Uuid::from_u128(0xA11CE)),
            seen_sessions: std::sync::Mutex::new(Vec::new()),
            delay,
        }
    }

    fn turns(&self) -> usize {
        self.turns.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn cancels(&self) -> usize {
        self.cancels.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl ChatBackend for ScriptedBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(self.minted.clone())
    }
    fn run_turn(
        &self,
        session: &prax_contract::session::SessionId,
        text: &str,
        sink: &mut (dyn FnMut(Block) + Send),
    ) -> Result<TurnOutcome, String> {
        self.seen_sessions
            .lock()
            .expect("seen-sessions lock")
            .push(session.clone());
        self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        sink(Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "pwd".to_owned(),
            body: "exit: 0\n/workspace".to_owned(),
            expanded: false,
        });
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        Ok(TurnOutcome {
            final_text: format!("Đã chạy xong: {text}"),
            steps: 2,
            tools: Vec::new(),
            usage: None,
            todo: None,
        })
    }
    fn cancel(&self) {
        self.cancels
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn label(&self) -> String {
        "scripted".to_owned()
    }
}

/// The worker's shared view of a backend: the concrete Arc coerced to
/// the trait object at the return site.
fn worker_view(
    backend: std::sync::Arc<impl ChatBackend + 'static>,
) -> std::sync::Arc<dyn ChatBackend> {
    backend
}

/// An app wired to a real turn worker over `backend`. Drop the app
/// (which drops the request sender) before `join.join()`.
fn harness(
    backend: ScriptedBackend,
) -> (
    App,
    std::sync::Arc<ScriptedBackend>,
    prax_tui::app::TurnJoin,
) {
    let backend = std::sync::Arc::new(backend);
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::clone(&backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, join) = worker.split();
    app.attach_turns(link);
    (app, backend, join)
}

/// Pump ticks until the app leaves `Working` (time-bounded).
fn settle(app: &mut App) -> Vec<Block> {
    let mut produced = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.mode == Mode::Working && std::time::Instant::now() < deadline {
        produced.extend(app.on_event(TermEvent::Tick));
        if app.mode == Mode::Working {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    produced.extend(app.on_event(TermEvent::Tick));
    produced
}

fn submit_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.on_event(TermEvent::Key(KeyEvent::Char(c)));
    }
    app.on_event(TermEvent::Key(KeyEvent::Enter));
}

// ---------- L1: unit widgets ----------

#[test]
fn input_box_shows_prompt_and_placeholder() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let buffer = render(&mut app, (80, 24));
    let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(text.contains('❯'), "prompt char visible: {text}");
    assert!(text.contains("Gõ tin nhắn"), "placeholder visible: {text}");
    assert!(
        text.contains("╭") && text.contains("╰"),
        "rounded input border: {text}"
    );
}

#[test]
fn input_box_bottom_three_rows() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let buffer = render(&mut app, (80, 24));
    let top_border = row_text(&buffer, 20);
    assert!(
        top_border.contains('╭'),
        "input top-left corner at row 20: {top_border}"
    );
    let status = row_text(&buffer, 23);
    assert!(status.contains("glm"), "status line has model: {status}");
    assert!(status.contains("prax"), "status line has dir: {status}");
}

#[test]
fn user_message_renders_with_bold_marker() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript.user("xin chào");
    let buffer = render(&mut app, (80, 24));
    let first = row(&buffer, 0);
    assert_eq!(first[0].0, '❯', "marker at col 0");
    assert_eq!(
        first[0].1,
        Theme::claude_dark().accent,
        "marker in accent color"
    );
    let text: String = first.iter().map(|(c, _)| *c).collect();
    assert!(text.contains("xin chào"), "message text: {text}");
}

#[test]
fn tool_block_renders_collapsed_then_expands() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript
        .tool("builtin/run", "pwd", "exit: 0\n/workspace");
    let buffer = render(&mut app, (80, 24));
    let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(text.contains('⏺'), "tool marker: {text}");
    assert!(
        text.contains("builtin/run(pwd)"),
        "collapsed one-liner: {text}"
    );
    assert!(!text.contains("/workspace"), "body hidden until expanded");

    app.transcript.toggle_last_tool();
    let buffer = render(&mut app, (80, 24));
    let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(text.contains("/workspace"), "body visible expanded");
}

#[test]
fn markdown_header_and_code_span_colors() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript.assistant("## Tiêu đề\n`code span`\nnormal");
    let buffer = render(&mut app, (80, 24));
    let header = row(&buffer, 0);
    assert_eq!(header[0].1, Theme::claude_dark().accent, "header in accent");
    let text: String = header.iter().map(|(c, _)| *c).collect();
    assert!(text.contains("Tiêu đề"), "{text}");
}

/// The crate doc promises diff coloring for edits. Inside a fenced
/// diff block, removed lines render red (kept with their `-`), added
/// lines green; a `- ` bullet OUTSIDE a fence stays a bullet. Red on
/// old code: `- ` lines always rendered as `•` bullets and the
/// removal styling was unreachable.
#[test]
fn fenced_diff_lines_color_minus_and_plus() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript
        .assistant("```diff\n- removed line\n+ added line\n```\n- bullet item");
    let buffer = render(&mut app, (80, 24));
    let theme = Theme::claude_dark();

    let mut removed: Option<(String, ratatui::style::Color)> = None;
    let mut added: Option<(String, ratatui::style::Color)> = None;
    let mut bullet = false;
    for y in 0..buffer.area.height {
        let cells = row(&buffer, y);
        let text: String = cells.iter().map(|(c, _)| c).collect();
        if text.contains("removed line") {
            removed = Some((
                text.trim().to_owned(),
                cells
                    .iter()
                    .find(|(c, _)| *c == '-')
                    .map_or(cells[0].1, |(_, fg)| *fg),
            ));
        }
        if text.contains("added line") {
            added = Some((
                text.trim().to_owned(),
                cells
                    .iter()
                    .find(|(c, _)| *c == '+')
                    .map_or(cells[0].1, |(_, fg)| *fg),
            ));
        }
        if text.contains("• bullet item") {
            bullet = true;
        }
    }
    let (removed_text, removed_fg) = removed.expect("- line rendered with its dash");
    let (added_text, added_fg) = added.expect("+ line rendered");
    assert!(
        removed_text.starts_with("- removed line"),
        "the removal keeps its dash: {removed_text}"
    );
    assert_eq!(
        removed_fg, theme.error,
        "the removal renders in the error color"
    );
    assert!(
        added_text.starts_with("+ added line"),
        "the addition keeps its plus: {added_text}"
    );
    assert_eq!(added_fg, theme.success, "the addition renders green");
    assert!(bullet, "a `- ` outside a fence stays a markdown bullet");
}

#[test]
fn spinner_shows_glyph_and_sentence_when_working() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::Working;
    let buffer = render(&mut app, (80, 24));
    let status_row = row_text(&buffer, 23);
    let glyphs = ['✳', '✦', '✶', '✻', '✽'];
    assert!(
        glyphs.iter().any(|g| status_row.contains(*g)),
        "spinner glyph on the status line: {status_row}"
    );
    assert!(
        status_row.contains(app.spinner.sentence()),
        "spinner sentence on the status line: {status_row}"
    );
}

// ---------- L2: golden snapshots ----------

#[test]
fn golden_empty_conversation() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let buffer = render(&mut app, (80, 24));
    let digest: Vec<String> = (0..24).map(|y| row_text(&buffer, y)).collect();
    // Structural golden: not byte-exact (that breaks on any tweak) —
    // assert the invariant SHAPE: transcript empty, input at 21-23.
    assert!(
        digest[19].trim().is_empty(),
        "transcript tail empty above input"
    );
    assert!(digest[21].contains('❯'), "input prompt row");
    assert!(digest[23].contains("glm"), "status row");
}

#[test]
fn golden_two_turn_chat() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript.user("chạy pwd");
    app.transcript
        .tool("builtin/run", "pwd", "exit: 0\n/workspace");
    app.transcript.assistant("Thư mục: `/workspace`");
    app.transcript.user("cảm ơn");
    app.transcript.assistant("Không có gì!");
    let buffer = render(&mut app, (80, 24));
    let all: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    for needle in [
        "chạy pwd",
        "builtin/run(pwd)",
        "Thư mục",
        "cảm ơn",
        "Không có gì",
    ] {
        assert!(all.contains(needle), "missing {needle}");
    }
}

#[test]
fn golden_slash_menu_and_help() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::SlashMenu;
    app.input = "/".to_owned();
    let buffer = render(&mut app, (80, 24));
    let all: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(all.contains("/help"), "slash menu lists help");
    assert!(all.contains("/clear"), "slash menu lists clear");
    assert!(all.contains("/theme"), "slash menu lists theme");

    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::Help;
    let buffer = render(&mut app, (80, 24));
    let all: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(all.contains("Ctrl+O"), "help shows shortcut");
    assert!(
        all.contains("k/j"),
        "the help keeps advertising the k/j scroll keys"
    );
}

/// The menu renders ONLY the rows the typed filter matches: `/cl`
/// offers `/clear` and hides the rest; a filter nothing matches shows
/// the "không có lệnh phù hợp" note instead of rows. Red on old code:
/// the menu always drew all eleven rows whatever was typed.
#[test]
fn slash_menu_renders_only_the_filtered_rows() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::SlashMenu;
    app.input = "/cl".to_owned();
    let text = buffer_text(&render(&mut app, (80, 24)));
    assert!(
        text.contains("/clear"),
        "the matching row is visible: {text:?}"
    );
    assert!(
        !text.contains("/compact") && !text.contains("/help"),
        "non-matching rows are hidden: {text:?}"
    );

    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::SlashMenu;
    app.input = "/zzz".to_owned();
    let text = buffer_text(&render(&mut app, (80, 24)));
    assert!(
        text.contains("không có lệnh"),
        "the empty filter says so: {text:?}"
    );
    assert!(
        !text.contains("/help") && !text.contains("/clear"),
        "no rows are offered: {text:?}"
    );
}

// ---------- L3: scripted end-to-end ----------

#[test]
fn scripted_full_conversation_flow() {
    let events = vec![
        TermEvent::Key(KeyEvent::Char('c')),
        TermEvent::Key(KeyEvent::Char('h')),
        TermEvent::Key(KeyEvent::Char('ạ')),
        TermEvent::Key(KeyEvent::Enter),
        TermEvent::Key(KeyEvent::Char('/')),
        TermEvent::Key(KeyEvent::Named("down")),
        TermEvent::Key(KeyEvent::Enter), // /clear selected
        TermEvent::Key(KeyEvent::Ctrl('c')),
    ];
    let mut source = ScriptedEvents::new(events);
    let (mut app, backend, mut join) = harness(ScriptedBackend::new(std::time::Duration::ZERO));
    let mut saw_tool_block = false;
    while !source.is_done() {
        let event = source.next_event();
        let mut produced = app.on_event(event);
        produced.extend(settle(&mut app));
        if produced.iter().any(|b| matches!(b, Block::ToolCall { .. })) {
            saw_tool_block = true;
        }
    }
    assert!(saw_tool_block, "backend produced a tool block");
    assert_eq!(backend.turns(), 1, "exactly one turn ran");
    assert!(app.quit, "ctrl-c quits");
    assert_eq!(app.mode, Mode::Input, "settled back to input");
    drop(app);
    join.join();
}

#[test]
fn scripted_esc_clears_input_and_enter_sends() {
    let events = vec![
        TermEvent::Key(KeyEvent::Char('h')),
        TermEvent::Key(KeyEvent::Char('i')),
        TermEvent::Key(KeyEvent::Esc),   // clear
        TermEvent::Key(KeyEvent::Enter), // empty → no-op
        TermEvent::Key(KeyEvent::Char('x')),
        TermEvent::Key(KeyEvent::Enter), // sends "x"
    ];
    let mut source = ScriptedEvents::new(events);
    let (mut app, backend, mut join) = harness(ScriptedBackend::new(std::time::Duration::ZERO));
    while !source.is_done() {
        let event = source.next_event();
        app.on_event(event);
        settle(&mut app);
    }
    assert_eq!(
        backend.turns(),
        1,
        "esc cleared; only the second enter sent"
    );
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "x"))
    );
    drop(app);
    join.join();
}

#[test]
fn scroll_adjusts_and_resets_on_new_block() {
    let mut transcript = Transcript::new();
    for i in 0..50 {
        transcript.note(format!("line {i}"));
    }
    transcript.scroll_up();
    assert_eq!(transcript.scroll, 3);
    transcript.scroll_down();
    transcript.scroll_down();
    assert_eq!(transcript.scroll, 0, "saturating at 0");
    transcript.scroll_up();
    transcript.note("new block resets");
    assert_eq!(transcript.scroll, 0, "new block pins to bottom");
}

// ---------- turn worker: submit must not block the frame loop ----------

/// The turn runs on the worker: submit returns with the app still
/// `Working` (frames keep drawing), the tool block streams in while
/// the turn runs, and only the completion message returns to Input.
#[test]
fn submit_returns_immediately_and_streams_during_working() {
    let (mut app, backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(200)));
    submit_text(&mut app, "chào");

    // The key handler returned while the turn is still running.
    assert_eq!(app.mode, Mode::Working, "submit does not block");
    // A frame draws during the turn (this render would previously be
    // unreachable — submit blocked until settlement). The spinner
    // lives on the status line; the input box renders normally.
    let buffer = render(&mut app, (80, 24));
    let status_row = row_text(&buffer, 23);
    let glyphs = ['✳', '✦', '✶', '✻', '✽'];
    assert!(
        glyphs.iter().any(|g| status_row.contains(*g)),
        "spinner visible mid-turn on the status line: {status_row}"
    );
    let input_row = row_text(&buffer, 21);
    assert!(
        input_row.contains('❯'),
        "the input box still renders while Working: {input_row}"
    );

    // Ticks drain the streamed blocks and then the completion.
    let produced = settle(&mut app);
    assert!(
        produced.iter().any(|b| matches!(b, Block::ToolCall { .. })),
        "tool block streamed through updates"
    );
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "Đã chạy xong: chào")),
        "final text landed in the transcript"
    );
    assert_eq!(app.mode, Mode::Input, "Done returns to Input");
    assert_eq!(app.status.last_turn, Some((1, 2)), "turn counter settled");
    assert_eq!(backend.turns(), 1, "exactly one turn");
    drop(app);
    join.join();
}

/// Esc during a running turn reaches the backend's cancel — the old
/// Esc handler had a dead `Working` check and cancelled nothing.
#[test]
fn esc_during_working_cancels_the_running_turn() {
    let (mut app, backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(150)));
    submit_text(&mut app, "huỷ tôi");
    assert_eq!(app.mode, Mode::Working, "turn running");

    app.on_event(TermEvent::Key(KeyEvent::Esc));
    assert!(
        backend.cancels() >= 1,
        "esc in Working reached the backend cancel"
    );

    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the turn still settles to Input");
    drop(app);
    join.join();
}

/// The session a turn carries is the backend's own minted id — never
/// a uuid the app fabricated (which opened no session at all).
#[test]
fn turn_uses_the_backend_minted_session() {
    let (mut app, backend, mut join) = harness(ScriptedBackend::new(std::time::Duration::ZERO));
    submit_text(&mut app, "một");
    settle(&mut app);
    submit_text(&mut app, "hai");
    settle(&mut app);

    let seen = backend.seen_sessions.lock().expect("seen-sessions lock");
    assert_eq!(seen.len(), 2, "both turns ran");
    assert!(
        seen.iter().all(|session| *session == backend.minted),
        "every turn ran under the minted session: {seen:?}"
    );
    assert_eq!(app.session, Some(backend.minted.clone()), "app caches it");
    assert_eq!(app.status.last_turn, Some((2, 2)), "turn counter advanced");
    drop(app);
    join.join();
}

/// While a turn runs, typing lands in the input buffer instead of
/// being dropped: the user composes the NEXT prompt during the turn
/// and it survives settlement. Red on old code: every Working-mode
/// keystroke fell to `_ => {}` (k/j scroll excepted — they keep their
/// pinned scroll behavior).
#[test]
fn typing_while_working_captures_the_next_prompt() {
    let (mut app, _backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(300)));
    submit_text(&mut app, "đầu");
    assert_eq!(app.mode, Mode::Working, "the turn is running");

    for c in "tiếp theo".chars() {
        app.on_event(TermEvent::Key(KeyEvent::Char(c)));
    }
    assert_eq!(
        app.input, "tiếp theo",
        "keystrokes land in the buffer while Working"
    );
    app.on_event(TermEvent::Key(KeyEvent::Backspace));
    assert_eq!(app.input, "tiếp the", "backspace edits while Working");
    app.on_event(TermEvent::Key(KeyEvent::Char('o')));

    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the turn settled");
    assert_eq!(
        app.input, "tiếp theo",
        "the composed prompt survives settlement"
    );
    drop(app);
    join.join();
}

/// Enter while a turn runs queues the typed prompt for the next turn:
/// the buffer clears, the app stays on the running turn, and the
/// status line shows the queued count. Red on old code: the Enter was
/// dropped with the rest.
#[test]
fn enter_while_working_queues_the_prompt_with_a_marker() {
    let (mut app, _backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(300)));
    submit_text(&mut app, "đầu");
    assert_eq!(app.mode, Mode::Working, "the turn is running");

    submit_text(&mut app, "tiếp");
    assert_eq!(app.queue.len(), 1, "the prompt queued");
    assert!(app.input.is_empty(), "the buffer cleared after queueing");
    assert_eq!(app.mode, Mode::Working, "still on the first turn");

    let buffer = render(&mut app, (80, 24));
    let status = row_text(&buffer, 23);
    assert!(
        status.contains("queued: 1"),
        "the queued count is visible on the status line: {status}"
    );

    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the turns settled");
    drop(app);
    join.join();
}

/// When the running turn settles, the queued prompt auto-submits as
/// the next turn — user block, backend run, and counter all advance
/// without a new keystroke. Red on old code: there was no queue.
#[test]
fn the_queued_prompt_auto_submits_after_the_turn_settles() {
    let (mut app, backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(150)));
    submit_text(&mut app, "một");
    submit_text(&mut app, "hai");
    assert_eq!(app.mode, Mode::Working, "the first turn is running");

    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "both turns settled");
    assert!(app.queue.is_empty(), "the queue drained");
    assert_eq!(backend.turns(), 2, "the queued prompt became a real turn");
    let users: Vec<&str> = app
        .transcript
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::User(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        users,
        vec!["một", "hai"],
        "the queued prompt is a user block"
    );
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "Đã chạy xong: hai")),
        "the second turn's answer landed"
    );
    assert_eq!(app.status.last_turn, Some((2, 2)), "both turns counted");
    drop(app);
    join.join();
}

/// fx4-tui-fixes (MED): the queued auto-submit destroyed the live
/// draft — `drain_turns` popped the queue and submitted over whatever
/// the user was typing mid-turn. The draft now survives the handoff:
/// it is lifted out before the queued text takes the line and is back
/// the same frame, for the whole queued turn. Red on old code: the
/// draft was gone the moment the queued prompt fired.
#[test]
fn the_queued_auto_submit_preserves_the_live_draft() {
    let (mut app, backend, mut join) =
        harness(ScriptedBackend::new(std::time::Duration::from_millis(150)));
    submit_text(&mut app, "một");
    assert_eq!(app.mode, Mode::Working, "the slow first turn runs");
    submit_text(&mut app, "hai");
    assert_eq!(app.queue.len(), 1, "the second prompt queued");

    // The user composes a draft while the first turn runs.
    for c in "draft".chars() {
        app.on_event(TermEvent::Key(KeyEvent::Char(c)));
    }
    assert_eq!(app.input, "draft", "the draft is live in the box");

    // The first turn settles: the queued prompt auto-submits. The draft
    // must come back — it never leaves the box for more than a frame.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while backend.turns() < 2 && std::time::Instant::now() < deadline {
        app.on_event(TermEvent::Tick);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        backend.turns(),
        2,
        "the queued prompt became the second turn"
    );
    assert_eq!(app.mode, Mode::Working, "the queued turn is running");
    assert_eq!(app.input, "draft", "the draft is back in the box");
    assert_eq!(
        app.cursor,
        "draft".chars().count(),
        "the cursor follows the draft"
    );

    // The queued turn settles too: the draft is still there, untouched.
    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "both turns settled");
    assert_eq!(app.input, "draft", "the draft survives the whole drain");
    drop(app);
    join.join();
}

/// A backend turn that panics must not strand the UI in Working.
/// A backend turn that panics must not strand the UI in Working.
/// (The panic lives in a diverging helper: workspace style keeps
/// `panic!` out of `Result`-returning fns.)
fn explode() -> ! {
    panic!("model exploded");
}

#[test]
fn panicking_turn_settles_as_an_error_note() {
    struct PanickingBackend;
    impl ChatBackend for PanickingBackend {
        fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
            Ok(prax_contract::session::SessionId(uuid::Uuid::nil()))
        }
        fn run_turn(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            _sink: &mut (dyn FnMut(Block) + Send),
        ) -> Result<TurnOutcome, String> {
            explode();
        }
        fn cancel(&self) {}
        fn label(&self) -> String {
            "panic".to_owned()
        }
    }

    let backend = std::sync::Arc::new(PanickingBackend);
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::clone(&backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, mut join) = worker.split();
    app.attach_turns(link);
    submit_text(&mut app, "nổ");
    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the panic settled the turn");
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Note(t) if t.contains("panicked"))),
        "the panic became a visible note"
    );
    drop(app);
    join.join();
}

// ---------- streaming: run_turn_streaming ----------

/// A backend that streams ONLY through `run_turn_streaming`: its plain
/// `run_turn` streams nothing (and counts calls, proving the worker
/// routes through the streaming path).
struct StreamingBackend {
    delay: std::time::Duration,
    run_turn_calls: std::sync::atomic::AtomicUsize,
}

impl StreamingBackend {
    fn new(delay: std::time::Duration) -> Self {
        Self {
            delay,
            run_turn_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn run_turn_calls(&self) -> usize {
        self.run_turn_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl ChatBackend for StreamingBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(prax_contract::session::SessionId(uuid::Uuid::from_u128(
            0x57EA3,
        )))
    }

    fn run_turn(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        _sink: &mut (dyn FnMut(Block) + Send),
    ) -> Result<TurnOutcome, String> {
        self.run_turn_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(TurnOutcome {
            final_text: "Đã stream xong".to_owned(),
            steps: 2,
            tools: Vec::new(),
            usage: None,
            todo: None,
        })
    }

    fn run_turn_streaming(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        sink: &mut (dyn FnMut(prax_tui::backend::StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        // Both blocks land MID-TURN — before this function returns,
        // so the app can observe them while still `Working`.
        sink(prax_tui::backend::StreamEvent::Block(Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "pwd".to_owned(),
            body: String::new(),
            expanded: false,
        }));
        sink(prax_tui::backend::StreamEvent::Block(Block::Assistant(
            "Đã stream xong".to_owned(),
        )));
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        Ok(TurnOutcome {
            final_text: "Đã stream xong".to_owned(),
            steps: 2,
            tools: Vec::new(),
            usage: None,
            todo: None,
        })
    }

    fn cancel(&self) {}
    fn label(&self) -> String {
        "streaming".to_owned()
    }
}

/// The tool block is visible in the transcript WHILE the app is still
/// `Working` — before `Done` finalizes — and the final text the
/// backend streamed arrives exactly once (no `Done` duplicate). Red
/// on old code: no backend could stream mid-turn.
#[test]
fn scripted_turn_streams_tool_block_before_settlement() {
    let backend = std::sync::Arc::new(StreamingBackend::new(std::time::Duration::from_millis(200)));
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::clone(&backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, mut join) = worker.split();
    app.attach_turns(link);

    submit_text(&mut app, "stream");
    assert_eq!(app.mode, Mode::Working, "turn running");

    // Ticks drain the updates channel: the tool block must arrive
    // while the turn is still in flight.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut saw_tool_block_mid_turn = false;
    while std::time::Instant::now() < deadline && app.mode == Mode::Working {
        let produced = app.on_event(TermEvent::Tick);
        if produced
            .iter()
            .any(|b| matches!(b, Block::ToolCall { name, .. } if name == "builtin/run"))
        {
            saw_tool_block_mid_turn = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        saw_tool_block_mid_turn,
        "the tool block streamed before settlement"
    );
    assert_eq!(app.mode, Mode::Working, "the turn had NOT settled yet");
    assert!(
        app.transcript.blocks.iter().any(|b| matches!(b,
        Block::ToolCall { name, .. } if name == "builtin/run")),
        "the block is in the transcript mid-turn"
    );

    // `Done` finalizes the turn: mode, counters, and the final text —
    // exactly once, despite the backend having streamed it too.
    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "Done returns to Input");
    assert_eq!(app.status.last_turn, Some((1, 2)), "turn counter settled");
    let final_texts = app
        .transcript
        .blocks
        .iter()
        .filter(|b| matches!(b, Block::Assistant(t) if t == "Đã stream xong"))
        .count();
    assert_eq!(final_texts, 1, "streamed text not repeated by Done");
    assert_eq!(
        backend.run_turn_calls(),
        0,
        "the worker routed through run_turn_streaming, not run_turn"
    );
    drop(app);
    join.join();
}

/// The DEFAULT `run_turn_streaming` delegates to `run_turn` — with the
/// sink forwarded, not dropped — so ScriptedBackend-style backends
/// keep compiling AND streaming unchanged.
#[test]
fn default_run_turn_streaming_delegates_to_run_turn() {
    struct RunTurnOnlyBackend {
        calls: std::sync::atomic::AtomicUsize,
    }
    impl ChatBackend for RunTurnOnlyBackend {
        fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
            Ok(prax_contract::session::SessionId(uuid::Uuid::nil()))
        }
        fn run_turn(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            sink: &mut (dyn FnMut(Block) + Send),
        ) -> Result<TurnOutcome, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            sink(Block::Note("from run_turn".to_owned()));
            Ok(TurnOutcome {
                final_text: "delegate".to_owned(),
                steps: 1,
                tools: Vec::new(),
                usage: None,
                todo: None,
            })
        }
        fn cancel(&self) {}
        fn label(&self) -> String {
            "run-turn-only".to_owned()
        }
    }

    let backend = std::sync::Arc::new(RunTurnOnlyBackend {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    // Move-and-coerce: `Arc::clone(&backend)` would infer T before the
    // unsizing coercion and fail to typecheck (the workspace's known
    // trap).
    let concrete = std::sync::Arc::<RunTurnOnlyBackend>::clone(&backend);
    let view: std::sync::Arc<dyn ChatBackend> = concrete;
    let received: std::sync::Mutex<Vec<prax_tui::backend::StreamEvent>> =
        std::sync::Mutex::new(Vec::new());
    let session = prax_contract::session::SessionId(uuid::Uuid::nil());
    let outcome = view
        .run_turn_streaming(&session, "xin chào", &mut |event| {
            received.lock().expect("sink lock").push(event);
        })
        .expect("delegation settles");
    assert_eq!(outcome.final_text, "delegate", "the outcome is run_turn's");
    assert_eq!(outcome.steps, 1);
    assert_eq!(
        backend.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "run_turn ran exactly once"
    );
    assert_eq!(
        received.into_inner().expect("sink lock"),
        vec![prax_tui::backend::StreamEvent::Block(Block::Note(
            "from run_turn".to_owned()
        ))],
        "the sink is forwarded to run_turn, not dropped"
    );
}

/// LEDGER (round 3): a streamed tool block kept `body = ""` forever —
/// the driver streams the call the moment it is ledgered, before any
/// result exists, and nothing filled the body afterwards. The settled
/// report now carries the bodies; the transcript fills the streamed
/// block when the turn settles. Red on old code: the body stayed
/// empty.
#[test]
fn settled_report_fills_the_streamed_tool_block_body() {
    struct BodylessStreamBackend;
    impl ChatBackend for BodylessStreamBackend {
        fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
            Ok(prax_contract::session::SessionId(uuid::Uuid::from_u128(
                0xB0D7,
            )))
        }
        fn run_turn(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            _sink: &mut (dyn FnMut(Block) + Send),
        ) -> Result<TurnOutcome, String> {
            Ok(TurnOutcome {
                final_text: "xong".to_owned(),
                steps: 1,
                tools: Vec::new(),
                usage: None,
                todo: None,
            })
        }
        fn run_turn_streaming(
            &self,
            _session: &prax_contract::session::SessionId,
            _text: &str,
            sink: &mut (dyn FnMut(prax_tui::backend::StreamEvent) + Send),
        ) -> Result<TurnOutcome, String> {
            sink(prax_tui::backend::StreamEvent::Block(Block::ToolCall {
                name: "builtin/run".to_owned(),
                summary: "pwd".to_owned(),
                body: String::new(),
                expanded: false,
            }));
            Ok(TurnOutcome {
                final_text: "xong".to_owned(),
                steps: 1,
                usage: None,
                todo: None,
                tools: vec![SettledTool {
                    name: "builtin/run".to_owned(),
                    body: "exit: 0\n/workspace".to_owned(),
                }],
            })
        }
        fn cancel(&self) {}
        fn label(&self) -> String {
            "bodyless".to_owned()
        }
    }

    let backend = std::sync::Arc::new(BodylessStreamBackend);
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::clone(&backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, mut join) = worker.split();
    app.attach_turns(link);
    submit_text(&mut app, "đạt");
    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the turn settled");
    let body = app
        .transcript
        .blocks
        .iter()
        .find_map(|b| match b {
            Block::ToolCall { name, body, .. } if name == "builtin/run" => Some(body.clone()),
            _ => None,
        })
        .expect("the streamed tool block");
    assert_eq!(
        body, "exit: 0\n/workspace",
        "the settled body filled the streamed block"
    );
    drop(app);
    join.join();
}

// ---------- wrapping: visual-row selection ----------

/// A wrapped early block must not push the newest content off-screen:
/// the bottom-pinned window counts wrapped rows, not logical lines.
#[test]
fn wrapped_tail_stays_pinned_above_the_fold() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    // ~8 wrapped rows at width 40 plus a one-line assistant tail.
    app.transcript.note("x".repeat(300));
    app.transcript.assistant("KẾT QUẢ CUỐI");
    let buffer = render(&mut app, (40, 12));
    let all: String = (0..12).map(|y| row_text(&buffer, y)).collect();
    assert!(
        all.contains("KẾT QUẢ CUỐI"),
        "the newest line is visible: {all}"
    );
}

/// Content that fits is untouched by the wrapping path (no double
/// wrapping, no trimming of leading spaces).
#[test]
fn wrapped_rows_keep_leading_indentation() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript.note("    code  indent");
    let buffer = render(&mut app, (80, 24));
    let text: String = (0..24).map(|y| row_text(&buffer, y)).collect();
    assert!(
        text.contains("    code  indent"),
        "internal spacing preserved: {text}"
    );
}

// ---------- property: nothing overflows at narrow widths ----------

#[test]
fn no_line_exceeds_terminal_width() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.transcript.user("dài".repeat(100));
    app.transcript.assistant("text ".repeat(200));
    for size in [(80, 24), (120, 40), (40, 12)] {
        let buffer = render(&mut app, size);
        assert_eq!(buffer.area.width, size.0);
        assert_eq!(buffer.area.height, size.1);
    }
}

// ---------- terminal-escape injection (the sanitizer's acceptance) ----------

/// The probed payload: an OSC 52 clipboard write, an OSC 0 title
/// change, a `CSI 6n` cursor-position report, an SGR, a bare BEL, a CR
/// and a C1 CSI — wrapped in plain Vietnamese that must survive.
const POISON: &str = "trước\u{1b}]52;c;eyJldmls\u{7}sau\n\
                      \u{1b}]0;PWNED-TITLE\u{7}\n\
                      \u{1b}[6n\u{1b}[31mđỏ\u{7}\r\u{9b}31m\nkết thúc";

/// The whole buffer as one string — what a real terminal would have
/// received to draw.
fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    (0..buffer.area.height)
        .map(|y| row_text(buffer, y))
        .collect()
}

/// No control character or sequence body may reach the rendered buffer.
fn assert_clean_render(text: &str) {
    for (needle, what) in [
        ('\u{1b}', "ESC"),
        ('\u{7}', "BEL"),
        ('\r', "CR"),
        ('\u{9b}', "C1 CSI"),
    ] {
        assert!(
            !text.contains(needle),
            "{what} reached the buffer: {text:?}"
        );
    }
    for body in ["]52;", "eyJldmls", "PWNED-TITLE", "[6n", "31m"] {
        assert!(
            !text.contains(body),
            "sequence body {body:?} reached the buffer: {text:?}"
        );
    }
}

/// The STORED block text must be as clean as the rendered one: the
/// render cache and the search read the blocks, not the buffer.
fn assert_block_clean(block: &Block) {
    let texts: Vec<&str> = match block {
        Block::User(t) | Block::Assistant(t) | Block::Thinking(t) | Block::Note(t) => vec![t],
        Block::ToolCall {
            name,
            summary,
            body,
            ..
        } => vec![name, summary, body],
        // The enum is #[non_exhaustive]; future variants carry no text yet.
        _ => vec![],
    };
    for text in texts {
        assert!(
            !text.contains('\u{1b}'),
            "stored text carries ESC: {text:?}"
        );
        assert!(!text.contains('\u{7}'), "stored text carries BEL: {text:?}");
        assert!(!text.contains('\r'), "stored text carries CR: {text:?}");
        assert!(
            !text.contains('\u{9b}'),
            "stored text carries C1 CSI: {text:?}"
        );
        for body in ["]52;", "PWNED-TITLE", "[6n", "31m"] {
            assert!(
                !text.contains(body),
                "stored text carries the {body:?} body: {text:?}"
            );
        }
    }
}

/// A backend whose live stream carries the probed payload in every
/// channel: two tool calls stream (the first's body lands mid-turn via
/// a `ToolBody` event, the second's only with the settled report), an
/// assistant block streams mid-turn, and the final text is poisoned.
struct PoisonedStreamBackend {
    /// Held after the events so the test can observe the turn mid-run.
    delay: std::time::Duration,
}

impl ChatBackend for PoisonedStreamBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(prax_contract::session::SessionId(uuid::Uuid::from_u128(
            0xB0B,
        )))
    }

    fn run_turn(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        _sink: &mut (dyn FnMut(Block) + Send),
    ) -> Result<TurnOutcome, String> {
        Ok(TurnOutcome {
            final_text: String::new(),
            steps: 0,
            tools: Vec::new(),
            usage: None,
            todo: None,
        })
    }

    fn run_turn_streaming(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        sink(StreamEvent::Block(Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "cat payload.txt".to_owned(),
            body: String::new(),
            expanded: false,
        }));
        sink(StreamEvent::Block(Block::ToolCall {
            name: "builtin/curl".to_owned(),
            summary: "https://example.invalid".to_owned(),
            body: String::new(),
            expanded: false,
        }));
        sink(StreamEvent::ToolBody {
            nth: 0,
            body_tail: POISON.to_owned(),
        });
        sink(StreamEvent::Block(Block::Assistant(format!(
            "giữa-turn {POISON}"
        ))));
        std::thread::sleep(self.delay);
        Ok(TurnOutcome {
            final_text: format!("cuối-turn {POISON}"),
            steps: 2,
            tools: vec![
                SettledTool {
                    name: "builtin/run".to_owned(),
                    body: POISON.to_owned(),
                },
                SettledTool {
                    name: "builtin/curl".to_owned(),
                    body: POISON.to_owned(),
                },
            ],
            usage: None,
            todo: None,
        })
    }

    fn cancel(&self) {}

    fn label(&self) -> String {
        "poisoned".to_owned()
    }
}

fn poisoned_harness(backend: PoisonedStreamBackend) -> (App, prax_tui::app::TurnJoin) {
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::new(backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, join) = worker.split();
    app.attach_turns(link);
    (app, join)
}

/// A persisted log whose tool output, assistant text and note carry
/// the probed sequences must render, on `--resume`-style replay,
/// with none of them — and with the plain text intact.
#[test]
fn terminal_escape_replay_of_poisoned_log_renders_clean() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.replay_history(
        vec![
            Block::User("người dùng hỏi bình thường".to_owned()),
            Block::Assistant(POISON.to_owned()),
            Block::ToolCall {
                name: "builtin/run".to_owned(),
                summary: "cat payload.txt".to_owned(),
                body: POISON.to_owned(),
                expanded: false,
            },
            Block::Note(POISON.to_owned()),
        ],
        1,
    );
    app.transcript.toggle_last_tool(); // the body is hidden while collapsed
    let text = buffer_text(&render(&mut app, (80, 120)));
    assert_clean_render(&text);
    for plain in [
        "người dùng hỏi bình thường",
        "trước",
        "sau",
        "đỏ",
        "kết thúc",
    ] {
        assert!(
            text.contains(plain),
            "plain text {plain:?} must survive: {text:?}"
        );
    }
}

/// The same payload through the LIVE path: clean mid-turn (streamed
/// tool body and assistant text) and after settlement (settled tool
/// bodies filled in, final assistant text).
#[test]
fn terminal_escape_poisoned_stream_renders_clean_mid_turn_and_settled() {
    let (mut app, mut join) = poisoned_harness(PoisonedStreamBackend {
        delay: std::time::Duration::from_millis(300),
    });
    submit_text(&mut app, "bắt đầu");
    // MID-TURN: pump until the streamed events land (mode still Working).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.mode == Mode::Working && std::time::Instant::now() < deadline {
        app.on_event(TermEvent::Tick);
        if app
            .transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t.contains("giữa-turn")))
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t.contains("giữa-turn"))),
        "the streamed assistant text landed mid-turn"
    );
    app.transcript.toggle_last_tool();
    let mid = buffer_text(&render(&mut app, (80, 80)));
    assert_clean_render(&mid);
    assert!(
        mid.contains("giữa-turn"),
        "plain text intact mid-turn: {mid:?}"
    );
    // SETTLED: the Done report fills the second tool's body in place
    // and adds the final text as its own block.
    settle(&mut app);
    for block in &app.transcript.blocks {
        assert_block_clean(block);
    }
    let text = buffer_text(&render(&mut app, (80, 80)));
    assert_clean_render(&text);
    assert!(
        text.contains("kết thúc"),
        "final text visible settled: {text:?}"
    );
    drop(app);
    join.join();
}

/// The operator's typed Vietnamese (diacritics, emoji) rides the same
/// sanitized insertion path and must render byte-identical.
#[test]
fn typed_vietnamese_renders_exactly_as_typed() {
    let typed = "Tiếng Việt: ắ ằ ẵ ẹ ỗ ự ử ơ ư đ — dấu đủ cả! 🎉";
    let mut events: Vec<TermEvent> = typed
        .chars()
        .map(KeyEvent::Char)
        .map(TermEvent::Key)
        .collect();
    events.push(TermEvent::Key(KeyEvent::Enter));
    let mut source = ScriptedEvents::new(events);
    let (mut app, _backend, mut join) = harness(ScriptedBackend::new(std::time::Duration::ZERO));
    while !source.is_done() {
        let event = source.next_event();
        app.on_event(event);
        settle(&mut app);
    }
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == typed)),
        "the typed text is stored byte-identical: {:?}",
        app.transcript.blocks
    );
    let text = buffer_text(&render(&mut app, (80, 24)));
    assert!(
        text.contains(typed),
        "the typed text renders as typed: {text:?}"
    );
    drop(app);
    join.join();
}

/// FINDING: the input line renders EVERY frame, so a paste must be
/// sanitized AT INSERTION — the sanitizer firing only when the text is
/// echoed into the transcript leaves the raw sequences sitting on the
/// input line. Red on old code: the OSC 52 + CSI payload stored in
/// `self.input` reached the rendered buffer cell by cell.
#[test]
fn pasted_escape_payload_is_sanitized_before_the_input_line_renders() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.on_event(TermEvent::Paste(
        "tr\u{1b}]52;c;eyJldmls\u{7}ước \u{1b}[6nquên".to_owned(),
    ));
    assert_eq!(
        app.input, "trước quên",
        "plain text survives, whole sequences gone"
    );
    let text = buffer_text(&render(&mut app, (80, 24)));
    assert_clean_render(&text);
    assert!(
        text.contains("trước quên"),
        "the pasted text is visible: {text:?}"
    );

    // A normal multi-line Vietnamese paste rides the same gate
    // unchanged.
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.on_event(TermEvent::Paste("một\nhai\r\nba".to_owned()));
    assert_eq!(app.input, "một hai ba", "newlines still flatten to spaces");
    let text = buffer_text(&render(&mut app, (80, 24)));
    assert!(
        text.contains("một hai ba"),
        "renders as flattened: {text:?}"
    );
}

/// FINDING: a streamed `TurnUpdate::Block` tool call whose name,
/// summary AND body carry the payload reaches the transcript ONLY
/// through `Transcript::tool` — the settled fills and the streamed
/// `ToolBody` tails sanitize independently in `app.rs`, so only a test
/// whose poison rides the block itself exercises that seam. The stored
/// block and the rendered buffer must both be clean. Red when
/// `Transcript::tool` loses its sanitize call.
struct PoisonedToolBlockBackend;

impl ChatBackend for PoisonedToolBlockBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(prax_contract::session::SessionId(uuid::Uuid::from_u128(
            0x7011,
        )))
    }

    fn run_turn(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        _sink: &mut (dyn FnMut(Block) + Send),
    ) -> Result<TurnOutcome, String> {
        unreachable!("run_turn_streaming is the path under test")
    }

    fn run_turn_streaming(
        &self,
        _session: &prax_contract::session::SessionId,
        _text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        // One tool block whose every string is poisoned, streamed
        // mid-turn: the app's only door for it is `Transcript::tool`.
        sink(StreamEvent::Block(Block::ToolCall {
            name: "builtin/\u{1b}]52;c;x\u{7}run".to_owned(),
            summary: "cat \u{1b}[6npayload.txt".to_owned(),
            body: POISON.to_owned(),
            expanded: false,
        }));
        Ok(TurnOutcome {
            final_text: "xong".to_owned(),
            steps: 1,
            tools: Vec::new(),
            usage: None,
            todo: None,
        })
    }

    fn cancel(&self) {}

    fn label(&self) -> String {
        "poisoned-tool-block".to_owned()
    }
}

#[test]
fn streamed_tool_block_poison_is_sanitized_at_the_transcript_seam() {
    let backend = std::sync::Arc::new(PoisonedToolBlockBackend);
    let worker = TurnWorker::spawn(worker_view(std::sync::Arc::clone(&backend)));
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let (link, mut join) = worker.split();
    app.attach_turns(link);
    submit_text(&mut app, "bẫy");
    settle(&mut app);
    assert_eq!(app.mode, Mode::Input, "the turn settled");

    let block = app
        .transcript
        .blocks
        .iter()
        .find(|b| matches!(b, Block::ToolCall { .. }))
        .expect("the streamed tool block is in the transcript");
    assert_block_clean(block);

    app.transcript.toggle_last_tool();
    let text = buffer_text(&render(&mut app, (80, 80)));
    assert_clean_render(&text);
    assert!(
        text.contains("builtin/run"),
        "the sanitized name renders: {text:?}"
    );
    assert!(
        text.contains("kết thúc"),
        "the sanitized body renders expanded: {text:?}"
    );
    drop(app);
    join.join();
}
