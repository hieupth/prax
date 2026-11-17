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
    turn: usize,
}

impl ChatBackend for FakeBackend {
    fn run_turn(
        &mut self,
        _session: &prax_contract::session::SessionId,
        text: &str,
        sink: &mut dyn FnMut(prax_tui::blocks::Block),
    ) -> Result<prax_tui::backend::TurnOutcome, String> {
        self.turn += 1;
        sink(prax_tui::blocks::Block::ToolCall {
            name: "builtin/run".to_owned(),
            summary: "pwd".to_owned(),
            body: "exit: 0\n/workspace".to_owned(),
            expanded: false,
        });
        let final_text = format!(
            "Lệnh đã chạy ({}). Bạn vừa nói: **{}** — câu trả lời mẫu.",
            self.turn, text
        );
        Ok(prax_tui::backend::TurnOutcome {
            final_text,
            steps: 2,
        })
    }

    fn cancel(&mut self) {}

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
    let mut backend = rt.block_on(prax_tui::backend::LocalBackend::boot(workspace, data_dir))?;
    let model = std::env::var("PRAX_LLM_MODEL").unwrap_or_else(|_| "glm".to_owned());
    let mut app = App::new(dir, model);
    let mut events = CrosstermEvents::new();

    crossterm::terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let _guard = RawModeGuard;
    let mut terminal = ratatui::init();

    loop {
        terminal
            .draw(|f| prax_tui::render::draw(f, &mut app))
            .map_err(|e| e.to_string())?;
        if app.quit {
            break;
        }
        let event = events.next_event();
        app.on_event(event, &mut backend);
    }
    ratatui::restore();
    Ok(())
}

/// Restore cooked mode on any exit path.
struct RawModeGuard;
impl Drop for RawModeGuard {
    fn drop(&mut self) {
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
    let mut backend = FakeBackend { turn: 0 };

    let screen = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(screen).map_err(|e| e.to_string())?;
    let mut frames = 0;
    while !script.is_done() {
        let event = script.next_event();
        app.on_event(event, &mut backend);
        terminal
            .draw(|f| prax_tui::render::draw(f, &mut app))
            .map_err(|e| e.to_string())?;
        frames += 1;
    }
    println!(
        "scripted run: {frames} frames, mode = {:?}, quit = {}",
        app.mode, app.quit
    );
    Ok(())
}
