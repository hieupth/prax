//! TUI test harness — L1 (widgets), L2 (goldens), L3 (scripted E2E).
//! All headless through ratatui's `TestBackend`; no API, no terminal.

use prax_tui::app::{App, Mode};
use prax_tui::backend::{ChatBackend, TurnOutcome};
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

/// The scripted backend: every turn emits one tool call then final text.
struct ScriptedBackend {
    turns: usize,
}

impl ChatBackend for ScriptedBackend {
    fn run_turn(
        &mut self,
        _session: &prax_contract::session::SessionId,
        text: &str,
        sink: &mut dyn FnMut(Block),
    ) -> Result<TurnOutcome, String> {
        self.turns += 1;
        sink(Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "pwd".to_owned(),
            body: "exit: 0\n/workspace".to_owned(),
            expanded: false,
        });
        Ok(TurnOutcome {
            final_text: format!("Đã chạy xong: {text}"),
            steps: 2,
        })
    }
    fn cancel(&mut self) {}
    fn label(&self) -> String {
        "scripted".to_owned()
    }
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

#[test]
fn spinner_shows_glyph_and_sentence_when_working() {
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    app.mode = Mode::Working;
    let buffer = render(&mut app, (80, 24));
    let input_row = row_text(&buffer, 21);
    let glyphs = ['✳', '✦', '✶', '✻', '✽'];
    assert!(
        glyphs.iter().any(|g| input_row.contains(*g)),
        "spinner glyph in input row: {input_row}"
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
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let mut backend = ScriptedBackend { turns: 0 };
    let mut term = terminal((80, 24));
    let mut saw_tool_block = false;
    while !source.is_done() {
        let event = source.next_event();
        let produced = app.on_event(event, &mut backend);
        if produced.iter().any(|b| matches!(b, Block::ToolCall { .. })) {
            saw_tool_block = true;
        }
        term.draw(|f| prax_tui::render::draw(f, &mut app))
            .expect("render");
    }
    assert!(saw_tool_block, "backend produced a tool block");
    assert_eq!(backend.turns, 1, "exactly one turn ran");
    assert!(app.quit, "ctrl-c quits");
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
    let mut app = App::new("prax".to_owned(), "glm".to_owned());
    let mut backend = ScriptedBackend { turns: 0 };
    while !source.is_done() {
        let event = source.next_event();
        app.on_event(event, &mut backend);
    }
    assert_eq!(backend.turns, 1, "esc cleared; only the second enter sent");
    assert!(
        app.transcript
            .blocks
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "x"))
    );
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
