//! The blocking entry a host with a running gateway calls: attach,
//! replay, and run the terminal event loop on the calling thread.

use crate::Mode;
use crate::app::App;
use crate::app::TurnWorker;
use crate::backend::ChatBackend;
use crate::events::CrosstermEvents;
use crate::events::EventSource as _;
use crate::gateway::GatewayBackend;
use crate::gateway::Resume;

/// Run the TUI against a RUNNING gateway at `http://127.0.0.1:{port}`,
/// presenting `token` as the bearer credential, starting the
/// conversation per `resume`. This is the crate's one entry: the
/// terminal event loop runs on the calling thread (a blocking call —
/// hosts that own an async runtime wrap it in `spawn_blocking`).
///
/// # Errors
///
/// The gateway is unreachable, refused the token, or refused the
/// attach; `--continue` finds no session; a replay or a terminal
/// draw fails — one human-readable string per failure.
pub fn run_against(port: u16, token: Option<String>, resume: Resume) -> Result<(), String> {
    let dir = std::env::current_dir()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "prax".to_owned());

    let backend = GatewayBackend::connect(port, token)?;
    let mut app = App::new(dir, backend.label());
    // The resume flags land BEFORE the first frame: the transcript
    // opens already showing the persisted conversation.
    if let Some((session, replayed)) = backend.resolve_resume(resume)? {
        app.session = Some(session);
        app.replay_history(replayed.blocks, replayed.turns);
        app.status.todo = replayed.todo;
    }
    // The turn worker owns turn execution off the UI thread; the event
    // loop drains its Block updates on ticks, so frames keep drawing
    // while a turn runs.
    let backend: std::sync::Arc<dyn ChatBackend> = std::sync::Arc::new(backend);
    let worker = TurnWorker::spawn(backend);
    let (link, mut join) = worker.split();
    app.attach_turns(link);
    let mut events = CrosstermEvents::new();

    crossterm::terminal::enable_raw_mode().map_err(|error| error.to_string())?;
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
            .draw(|frame| crate::render::draw(frame, &mut app))
            .map_err(|error| error.to_string())?;
        if app.quit {
            break;
        }
        let event = events.next_event();
        app.on_event(event);
    }
    ratatui::restore();
    // Best-effort cancel, then release the request sender (the worker
    // exits its loop) and wait for the turn to settle.
    if app.mode == Mode::Working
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
