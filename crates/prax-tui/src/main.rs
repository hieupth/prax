//! prax-tui — the standalone binary: a thin shell over the gateway
//! client. It attaches to a RUNNING gateway — the endpoint comes from
//! the same environment the server reads (`PRAX_PORT`, default 7481;
//! `PRAX_GATEWAY_TOKEN`) — and adds no flag beyond the resume flags.
//!
//! ```text
//! prax-tui                          interactive against the gateway
//! prax-tui --continue               reopen the most recently modified session
//! prax-tui --resume <session-id>    reopen exactly that session
//! prax-tui --test-script <file>     headless scripted run (fake backend)
//! ```
//! The scripted file: one event per line — `key:<c>` for a char,
//! `key:enter`, `key:esc`, `key:up/down`, `key:ctrl-o`, `scroll:up`,
//! `scroll:down`, `frame` (advance a few ticks).

#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use prax_tui::app::App;
use prax_tui::backend::ChatBackend;
use prax_tui::events::EventSource as _;
use prax_tui::events::{KeyEvent, ScriptedEvents, TermEvent};
use prax_tui::gateway::Resume;
use prax_tui::run_against;

// A CLI's own stdout is its face; printing is the point.

/// The default gateway port — the same default the server resolves.
const DEFAULT_PORT: u16 = 7481;

/// Where the conversation starts.
enum Start {
    /// No flag: a fresh conversation.
    Fresh,
    /// `--continue`: reopen the most recently modified session on the
    /// gateway.
    Continue,
    /// `--resume <id>`: reopen exactly that session.
    Resume(prax_contract::session::SessionId),
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut script = None;
    let mut start = Start::Fresh;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--test-script" => match args.next() {
                Some(path) => script = Some(path),
                None => usage(),
            },
            "--continue" => start = Start::Continue,
            "--resume" => match args.next() {
                Some(id) => match id.parse::<uuid::Uuid>() {
                    Ok(id) => start = Start::Resume(prax_contract::session::SessionId(id)),
                    Err(error) => {
                        eprintln!("prax-tui: --resume needs a session id (a uuid): {error}");
                        std::process::exit(2);
                    }
                },
                None => usage(),
            },
            _ => usage(),
        }
    }
    let port = std::env::var("PRAX_PORT")
        .ok()
        .and_then(|raw| raw.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    let token = std::env::var("PRAX_GATEWAY_TOKEN").ok();
    let resume = match start {
        Start::Fresh => Resume::Fresh,
        Start::Continue => Resume::Continue,
        Start::Resume(id) => Resume::Session(id),
    };
    let code = match run(script, port, token, resume) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prax-tui: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn usage() -> ! {
    eprintln!("usage: prax-tui [--continue] [--resume <session-id>] [--test-script <file>]");
    std::process::exit(2);
}

/// The scripted backend used by --test-script: replies with one canned
/// tool call + final text per turn, no gateway, no attach.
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
            todo: None,
        })
    }

    fn cancel(&self) {}

    fn label(&self) -> String {
        "fake".to_owned()
    }
}

fn run(
    script: Option<String>,
    port: u16,
    token: Option<String>,
    resume: Resume,
) -> Result<(), String> {
    let dir = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "prax".to_owned());

    match script {
        None => run_against(port, token, resume),
        Some(path) => {
            if !matches!(resume, Resume::Fresh) {
                return Err("--test-script runs a fresh scripted conversation; \
                            drop --continue/--resume"
                    .to_owned());
            }
            scripted(dir, &path)
        }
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
