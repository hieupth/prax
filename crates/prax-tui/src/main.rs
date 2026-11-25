//! prax-tui — the binary: interactive (crossterm) or scripted
//! (`--test-script`).
//!
//! ```text
//! prax-tui                          interactive over the real stack
//! prax-tui --test-script <file>     headless scripted run (fake backend)
//! ```
//! The scripted file: one event per line — `key:<c>` for a char,
//! `key:enter`, `key:esc`, `key:up/down`, `key:ctrl-o`, `scroll:up`,
//! `scroll:down`, `frame` (advance a few ticks).

#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use prax_tui::app::App;
use prax_tui::backend::ChatBackend;
use prax_tui::events::{CrosstermEvents, EventSource, KeyEvent, ScriptedEvents, TermEvent};

// A CLI's own stdout is its face; printing is the point.

fn main() {
    let mut args = std::env::args().skip(1);
    let script = match (args.next().as_deref(), args.next()) {
        (Some("--test-script"), Some(path)) => Some(path),
        (None, None) => None,
        _ => {
            eprintln!("usage: prax-tui [--test-script <file>]");
            std::process::exit(2);
        }
    };
    let code = match run(script) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prax-tui: {error}");
            1
        }
    };
    std::process::exit(code);
}

/// The scripted backend used by --test-script: replies with one canned
/// tool call + final text per turn, no API, no boot.
struct FakeBackend {
    turn: std::sync::atomic::AtomicUsize,
}

impl ChatBackend for FakeBackend {
    fn new_session(&self) -> Result<prax_contract::session::SessionId, String> {
        Ok(prax_contract::session::SessionId(uuid::Uuid::nil()))
    }

    fn run_turn(
        &self,
        _session: &prax_contract::session::SessionId,
        text: &str,
        sink: &mut (dyn FnMut(prax_tui::blocks::Block) + Send),
    ) -> Result<prax_tui::backend::TurnOutcome, String> {
        let turn = self.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        sink(prax_tui::blocks::Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "pwd".to_owned(),
            body: "exit: 0\n/workspace".to_owned(),
            expanded: false,
        });
        let final_text =
            format!("Lệnh đã chạy ({turn}). Bạn vừa nói: **{text}** — câu trả lời mẫu.");
        Ok(prax_tui::backend::TurnOutcome {
            final_text,
            steps: 2,
            tools: Vec::new(),
            usage: None,
        })
    }

    fn cancel(&self) {}

    fn label(&self) -> String {
        "fake".to_owned()
    }
}

fn run(script: Option<String>) -> Result<(), String> {
    let dir = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "prax".to_owned());

    match script {
        None => interactive(dir),
        Some(path) => scripted(dir, &path),
    }
}

fn interactive(dir: String) -> Result<(), String> {
    let workspace = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let data_dir = std::env::var("PRAX_DATA_DIR").map_or_else(
        |_| std::path::PathBuf::from("/tmp/prax-data"),
        std::path::PathBuf::from,
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let backend = rt.block_on(prax_tui::backend::LocalBackend::boot(workspace, data_dir))?;
    let model = std::env::var("PRAX_LLM_MODEL").unwrap_or_else(|_| "glm".to_owned());
    let mut app = App::new(dir, model);
    // The turn worker owns turn execution off the UI thread; the event
    // loop drains its Block updates on ticks, so frames keep drawing
    // while a turn runs.
    let backend: std::sync::Arc<dyn ChatBackend> = std::sync::Arc::new(backend);
    let worker = prax_tui::app::TurnWorker::spawn(backend);
    let (link, mut join) = worker.split();
    app.attach_turns(link);
    let mut events = CrosstermEvents::new();

    crossterm::terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let _guard = RawModeGuard;
    // INPUT AFFORDANCES (p0b-input-affordances): mouse capture (the
    // wheel scrolls the transcript) and bracketed paste (multi-line
    // paste reaches the input). Best-effort: a terminal that refuses
    // them still works, just without wheel/paste. Undone in the
    // guard's Drop.
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste,
    );
    let mut terminal = ratatui::init();

    loop {
        terminal
            .draw(|f| prax_tui::render::draw(f, &mut app))
            .map_err(|e| e.to_string())?;
        if app.quit {
            break;
        }
        let event = events.next_event();
        app.on_event(event);
    }
    ratatui::restore();
    // Best-effort cancel, then release the request sender (the worker
    // exits its loop) and wait for the turn to settle.
    if app.mode == prax_tui::Mode::Working
        && let Some(link) = &app.turns
    {
        link.cancel();
    }
    drop(app);
    join.join();
    Ok(())
}

/// Restore cooked mode on any exit path.
struct RawModeGuard;
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // INPUT AFFORDANCES (p0b-input-affordances): undo the enables
        // above, best-effort, before raw mode goes.
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::event::DisableBracketedPaste,
            crossterm::event::DisableMouseCapture,
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn scripted(dir: String, path: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut events = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let event = match line {
            "key:enter" => TermEvent::Key(KeyEvent::Enter),
            "key:esc" => TermEvent::Key(KeyEvent::Esc),
            "key:backspace" => TermEvent::Key(KeyEvent::Backspace),
            "key:up" => TermEvent::Key(KeyEvent::Named("up")),
            "key:down" => TermEvent::Key(KeyEvent::Named("down")),
            "key:ctrl-o" => TermEvent::Key(KeyEvent::Ctrl('o')),
            "key:ctrl-c" => TermEvent::Key(KeyEvent::Ctrl('c')),
            "scroll:up" => TermEvent::ScrollUp,
            "scroll:down" => TermEvent::ScrollDown,
            "frame" => {
                events.push(TermEvent::Tick);
                events.push(TermEvent::Tick);
                continue;
            }
            other => {
                if let Some(c) = other.strip_prefix("key:") {
                    TermEvent::Key(KeyEvent::Char(c.chars().next().unwrap_or('?')))
                } else {
                    TermEvent::Tick
                }
            }
        };
        events.push(event);
    }
    let mut script = ScriptedEvents::new(events);
    let mut app = App::new(dir, "fake".to_owned());
    let backend: std::sync::Arc<dyn ChatBackend> = std::sync::Arc::new(FakeBackend {
        turn: std::sync::atomic::AtomicUsize::new(0),
    });
    let worker = prax_tui::app::TurnWorker::spawn(std::sync::Arc::clone(&backend));
    let (link, _join) = worker.split();
    app.attach_turns(link);

    let screen = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(screen).map_err(|e| e.to_string())?;
    let mut frames = 0;
    while !script.is_done() {
        let event = script.next_event();
        app.on_event(event);
        terminal
            .draw(|f| prax_tui::render::draw(f, &mut app))
            .map_err(|e| e.to_string())?;
        frames += 1;
    }
    // Let the last submitted turn settle before the summary.
    let mut ticks = 0;
    while app.mode == prax_tui::Mode::Working && ticks < 10_000 {
        app.on_event(TermEvent::Tick);
        terminal
            .draw(|f| prax_tui::render::draw(f, &mut app))
            .map_err(|e| e.to_string())?;
        frames += 1;
        ticks += 1;
    }
    println!(
        "scripted run: {frames} frames, mode = {:?}, quit = {}",
        app.mode, app.quit
    );
    Ok(())
}
