//! `GatewayBackend` against a mock gateway the tests spin up: the wire
//! is scripted the way the real gateway frames it — committed events
//! carry the seq as the SSE id, the catch-up skips seqs at or before the
//! `after` cursor, gap frames are id-less, `events.json` pages cursor
//! gap-free — so the client is exercised exactly as production serves
//! it. The scenarios: one streamed turn (text delta, tool call, live
//! tool body, settlement), resume replay, gap re-sync, cancel, honest
//! mode/trust flips, and the readable-failure cases.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::Path;
use axum::extract::Query;
use axum::extract::Request;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::Stream;
use prax_contract::llm::ContentBlock;
use prax_contract::llm::TokenUsage;
use prax_contract::session::SessionEventData as Ev;
use prax_contract::session::SessionId;
use prax_contract::session::TurnEndReason;
use prax_contract::session::{
    AssistantSurface, AttemptId, DerivedSurface, SessionEvent, SessionSeq, StepId, SurfaceOp,
    Timestamp, TodoItem, TodoList, TodoStatus, TurnId,
};
use prax_contract::tool::Provenance;
use prax_contract::tool::ToolCallId;
use prax_contract::tool::ToolOutcome;
use prax_contract::wire;
use prax_tui::Resume;
use prax_tui::backend::{ChatBackend, StreamEvent};
use prax_tui::gateway::GatewayBackend;
use serde_json::json;

// ---------- the scripted gateway ----------

/// One scripted SSE frame the mock emits on subscribe.
#[derive(Clone)]
enum Step {
    /// The next committed event the mock has not emitted to THIS
    /// connection yet, skipping seqs at or before the subscribe cursor
    /// (the real catch-up's cut).
    Committed,
    /// A specific logged seq, whatever the cursor says — a frame the
    /// client should dedupe away (the subscribe/read overlap).
    Replay(u64),
    /// An id-less transient `assistant/delta` frame.
    Delta(&'static str),
    /// An id-less `events/gap` frame.
    Gap { missed: u64, resume: u64 },
    /// Hold the stream until a cancel POST lands (the mid-turn tool
    /// whose cancel the test issues).
    WaitCancel,
    /// Close the stream.
    End,
}

/// Everything the mock's handlers share.
struct Mock {
    /// When set, requests must present exactly this bearer token.
    required_token: Option<String>,
    /// The committed event log (all sessions share it; seqs are the
    /// vec indices).
    log: Mutex<Vec<SessionEvent>>,
    /// One script per subscribe, consumed in order. An exhausted list
    /// answers an unexpected subscribe with 503.
    scripts: Mutex<VecDeque<Vec<Step>>>,
    /// Registered sessions: (id, modified millis), newest last.
    sessions: Mutex<Vec<(String, u64)>>,
    /// Registered agents: (agent id, session id).
    agents: Mutex<Vec<(String, String)>>,
    /// The agent ids whose message route was hit.
    submits: Mutex<Vec<String>>,
    /// The agent ids whose cancel route was hit.
    cancel_hits: Mutex<Vec<String>>,
    /// Flipped by the cancel route; releases `WaitCancel`.
    cancelled: AtomicBool,
    /// Events the bind route appends (the continuation turn the
    /// gateway's driver commits once an agent drives the session).
    bind_appends: Mutex<Vec<Ev>>,
    /// The compaction ids handed out.
    compactions: Mutex<Vec<String>>,
    /// The rewind notes handed out.
    rewinds: Mutex<Vec<String>>,
    /// The live posture: (mode, trusted, model).
    posture: Mutex<(String, bool, String)>,
}

impl Mock {
    fn new() -> Self {
        Self {
            required_token: None,
            log: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::new()),
            sessions: Mutex::new(Vec::new()),
            agents: Mutex::new(Vec::new()),
            submits: Mutex::new(Vec::new()),
            cancel_hits: Mutex::new(Vec::new()),
            cancelled: AtomicBool::new(false),
            bind_appends: Mutex::new(Vec::new()),
            compactions: Mutex::new(Vec::new()),
            rewinds: Mutex::new(Vec::new()),
            posture: Mutex::new(("permissive".to_owned(), true, "scripted-model".to_owned())),
        }
    }

    /// Append one scripted event; its seq is the log position.
    fn push(&self, data: Ev) -> u64 {
        let mut log = self.log.lock().expect("log lock");
        let seq = u64::try_from(log.len()).unwrap_or(u64::MAX);
        log.push(ev(seq, data));
        seq
    }

    /// The script the NEXT subscribe consumes.
    fn script(&self, steps: Vec<Step>) {
        self.scripts.lock().expect("script lock").push_back(steps);
    }
}

/// One committed log event.
fn ev(seq: u64, data: Ev) -> SessionEvent {
    SessionEvent {
        seq: SessionSeq(seq),
        time: Timestamp(1),
        data,
    }
}

fn turn_start(turn: u64) -> Ev {
    Ev::TurnStart { turn: TurnId(turn) }
}

fn turn_end(turn: u64, reason: TurnEndReason) -> Ev {
    Ev::TurnEnd {
        turn: TurnId(turn),
        reason,
    }
}

fn step_start(turn: u64, step: u64) -> Ev {
    Ev::StepStart {
        turn: TurnId(turn),
        step: StepId(step),
    }
}

fn tool_call(turn: u64, step: u64, call: &str, name: &str, arguments: &str) -> Ev {
    Ev::ToolCall {
        turn: TurnId(turn),
        step: StepId(step),
        call: ToolCallId(call.to_owned()),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

/// A succeeded tool result whose model-visible text is `text`.
fn tool_result(turn: u64, step: u64, call: &str, text: &str) -> Ev {
    Ev::ToolResult {
        turn: TurnId(turn),
        step: StepId(step),
        call: ToolCallId(call.to_owned()),
        outcome: ToolOutcome::Succeeded {
            value: json!({ "text": text }),
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
            provenance: Provenance {
                provider: "scripted".to_owned(),
                operation: None,
                policy: None,
            },
        },
        surface: DerivedSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn assistant(turn: u64, step: u64, text: &str, usage: Option<TokenUsage>) -> Ev {
    Ev::AssistantMessage {
        turn: TurnId(turn),
        step: StepId(step),
        attempt: AttemptId(0),
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        usage,
        surface: AssistantSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn user_message(text: &str) -> Ev {
    Ev::UserMessage {
        message: prax_contract::llm::RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
        },
        surface: DerivedSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn system_message(text: &str) -> Ev {
    Ev::SystemMessage {
        message: text.to_owned(),
        surface: DerivedSurface {
            op: SurfaceOp::Append,
        },
    }
}

fn todo_event(items: &[(&str, TodoStatus)]) -> Ev {
    Ev::Todo(TodoList {
        items: items
            .iter()
            .map(|(content, status)| TodoItem {
                content: (*content).to_owned(),
                status: *status,
            })
            .collect(),
    })
}

fn committed_frame(event: &SessionEvent) -> Event {
    Event::default()
        .id(event.seq.0.to_string())
        .data(wire::to_line(event).expect("the event serializes"))
}

async fn auth(
    State(mock): State<Arc<Mock>>,
    request: Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(expected) = &mock.required_token {
        let expected = format!("Bearer {expected}");
        let ok = request
            .headers()
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|presented| presented == expected);
        if !ok {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "no"}))).into_response();
        }
    }
    next.run(request).await
}

#[derive(serde::Deserialize)]
struct Cursor {
    after: Option<u64>,
}

/// The SSE route: one scripted stream per subscribe. Frames walk the
/// script; past its end the stream holds open (the real feed never
/// ends) unless the script said `End`.
async fn events(
    State(mock): State<Arc<Mock>>,
    Path(_id): Path<String>,
    Query(cursor): Query<Cursor>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    let steps = mock
        .scripts
        .lock()
        .expect("script lock")
        .pop_front()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let after = cursor.after.unwrap_or(0);
    let hold = !steps.iter().any(|step| matches!(step, Step::End));
    let stream = futures_util::stream::unfold(
        SseState {
            mock,
            steps: VecDeque::from(steps),
            emitted: 0,
            after,
        },
        move |mut state| async move {
            loop {
                let Some(step) = state.steps.pop_front() else {
                    if hold {
                        // The real feed never ends: hold the connection
                        // open until the client drops it.
                        std::future::pending::<()>().await;
                    }
                    return None;
                };
                match step {
                    Step::Committed => {
                        let log = state.mock.log.lock().expect("log lock").clone();
                        // The real gateway's cut: `after=0` (or absent)
                        // serves the WHOLE log — a session's first event
                        // carries seq 0 and must reach the client.
                        while state.emitted < log.len()
                            && state.after > 0
                            && log[state.emitted].seq.0 <= state.after
                        {
                            state.emitted += 1;
                        }
                        match log.get(state.emitted) {
                            Some(event) => {
                                state.emitted += 1;
                                return Some((Ok(committed_frame(event)), state));
                            }
                            // The script promised an event the log does
                            // not hold: end visibly, the assertions
                            // catch it.
                            None => return None,
                        }
                    }
                    Step::Replay(seq) => {
                        let log = state.mock.log.lock().expect("log lock").clone();
                        let Ok(index) = usize::try_from(seq) else {
                            return None;
                        };
                        let event = log.get(index)?;
                        return Some((Ok(committed_frame(event)), state));
                    }
                    Step::Delta(fragment) => {
                        let body = json!({
                            "event": "assistant/delta",
                            "data": {"turn": 1, "step": 99, "fragment": fragment},
                        })
                        .to_string();
                        return Some((Ok(Event::default().data(body)), state));
                    }
                    Step::Gap { missed, resume } => {
                        let body = json!({
                            "event": "events/gap",
                            "missed": missed,
                            "resume": resume,
                        })
                        .to_string();
                        return Some((Ok(Event::default().data(body)), state));
                    }
                    Step::WaitCancel => {
                        while !state.mock.cancelled.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                    Step::End => return None,
                }
            }
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// The unfold state of one scripted SSE connection: the shared mock,
/// the steps not yet emitted, the log position this connection has
/// emitted through, and the subscribe cursor the cut filters by.
struct SseState {
    mock: Arc<Mock>,
    steps: VecDeque<Step>,
    emitted: usize,
    after: u64,
}

#[derive(serde::Deserialize)]
struct Page {
    after: Option<u64>,
}

async fn events_json(
    State(mock): State<Arc<Mock>>,
    Path(_id): Path<String>,
    Query(page): Query<Page>,
) -> Json<serde_json::Value> {
    let after = page.after.unwrap_or(0);
    let log = mock.log.lock().expect("log lock").clone();
    // The real gateway's cut: `after=0` (or absent) is the whole log.
    let lines: Vec<String> = log
        .iter()
        .filter(|event| after == 0 || event.seq.0 > after)
        .map(|event| wire::to_line(event).expect("the event serializes"))
        .collect();
    Json(json!({ "events": lines, "has_more": false }))
}

async fn create_agent(State(mock): State<Arc<Mock>>) -> Json<serde_json::Value> {
    let agent = uuid::Uuid::new_v4().to_string();
    let session = uuid::Uuid::new_v4().to_string();
    mock.agents
        .lock()
        .expect("agents lock")
        .push((agent.clone(), session.clone()));
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    mock.sessions
        .lock()
        .expect("sessions lock")
        .push((session, now));
    Json(json!({ "agent_id": agent }))
}

async fn bind_agent(
    State(mock): State<Arc<Mock>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    // The session must already be durable on the gateway: the bind
    // mints nothing (no new listing entry).
    let known = mock
        .sessions
        .lock()
        .expect("sessions lock")
        .iter()
        .any(|(sid, _)| *sid == id);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    let agent = uuid::Uuid::new_v4().to_string();
    mock.agents
        .lock()
        .expect("agents lock")
        .push((agent.clone(), id.clone()));
    // The bound agent's continuation turn commits into THAT session.
    for data in mock
        .bind_appends
        .lock()
        .expect("bind appends lock")
        .drain(..)
    {
        mock.push(data);
    }
    Ok(Json(json!({ "agent_id": agent, "session_id": id })))
}

async fn agent_status(
    State(mock): State<Arc<Mock>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let agents = mock.agents.lock().expect("agents lock");
    let session = agents
        .iter()
        .find(|(agent, _)| *agent == id)
        .map(|(_, session)| session.clone())
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({ "busy": false, "session_id": session })))
}

#[derive(serde::Deserialize)]
struct MessageBody {
    #[expect(dead_code, reason = "the mock admits every first submit")]
    command_id: String,
}

async fn submit(
    State(mock): State<Arc<Mock>>,
    Path(id): Path<String>,
    Json(_body): Json<MessageBody>,
) -> Json<serde_json::Value> {
    mock.submits.lock().expect("submits lock").push(id);
    Json(json!({ "admitted": true, "duplicate": false }))
}

async fn cancel(State(mock): State<Arc<Mock>>, Path(id): Path<String>) -> Json<serde_json::Value> {
    mock.cancel_hits.lock().expect("cancel lock").push(id);
    mock.cancelled.store(true, Ordering::SeqCst);
    Json(json!({ "cancelled": true }))
}

async fn list_sessions(State(mock): State<Arc<Mock>>) -> Json<serde_json::Value> {
    let mut sessions = mock.sessions.lock().expect("sessions lock").clone();
    sessions.sort_by_key(|(_, modified)| *modified);
    sessions.reverse();
    Json(json!({
        "sessions": sessions
            .iter()
            .map(|(id, modified)| json!({"id": id, "modified": modified}))
            .collect::<Vec<_>>(),
    }))
}

async fn compact(
    State(mock): State<Arc<Mock>>,
    Path(_id): Path<String>,
) -> Json<serde_json::Value> {
    let id = uuid::Uuid::new_v4().to_string();
    mock.compactions
        .lock()
        .expect("compactions lock")
        .push(id.clone());
    Json(json!({ "compaction": id }))
}

async fn rewind(State(mock): State<Arc<Mock>>, Path(_id): Path<String>) -> Json<serde_json::Value> {
    let note = "rewound: src/main.rs".to_owned();
    mock.rewinds
        .lock()
        .expect("rewinds lock")
        .push(note.clone());
    Json(json!({ "note": note }))
}

async fn current_mode(State(mock): State<Arc<Mock>>) -> Json<serde_json::Value> {
    let (mode, trusted, model) = mock.posture.lock().expect("posture lock").clone();
    Json(json!({ "mode": mode, "trusted": trusted, "model": model }))
}

#[derive(serde::Deserialize)]
struct ModeBody {
    mode: String,
}

async fn set_mode(
    State(mock): State<Arc<Mock>>,
    Json(body): Json<ModeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut posture = mock.posture.lock().expect("posture lock");
    if !posture.1 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "untrusted: /trust first" })),
        ));
    }
    body.mode.clone_into(&mut posture.0);
    Ok(Json(json!({ "mode": body.mode })))
}

async fn trust(State(mock): State<Arc<Mock>>) -> Json<serde_json::Value> {
    let mut posture = mock.posture.lock().expect("posture lock");
    "default".clone_into(&mut posture.0);
    posture.1 = true;
    Json(json!({ "trusted": true, "posture": "default" }))
}

fn router(mock: Arc<Mock>) -> Router {
    Router::new()
        .route("/v1/sessions", get(list_sessions))
        .route("/v1/agents", post(create_agent))
        .route("/v1/sessions/{id}/agents", post(bind_agent))
        .route("/v1/agents/{id}/status", get(agent_status))
        .route("/v1/agents/{id}/messages", post(submit))
        .route("/v1/agents/{id}/cancel", post(cancel))
        .route("/v1/sessions/{id}/events", get(events))
        .route("/v1/sessions/{id}/events.json", get(events_json))
        .route("/v1/sessions/{id}/compact", post(compact))
        .route("/v1/sessions/{id}/rewind", post(rewind))
        .route("/v1/mode", get(current_mode).post(set_mode))
        .route("/v1/trust", post(trust))
        .layer(axum::middleware::from_fn_with_state(
            std::sync::Arc::<Mock>::clone(&mock),
            auth,
        ))
        .with_state(mock)
}

/// Bind the mock on a fresh loopback port and serve it for the test's
/// lifetime (the serve task is detached; the test process outlives it).
async fn spawn_mock(mock: Mock) -> (std::net::SocketAddr, Arc<Mock>) {
    let mock = Arc::new(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the mock binds");
    let addr = listener.local_addr().expect("the mock names its address");
    let app = router(Arc::clone(&mock));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("the mock serves");
    });
    (addr, mock)
}

/// The full scripted first turn: turn brackets, two steps, one tool
/// call with its result, one assistant answer with usage — plus one
/// transient delta frame the transcript must survive.
fn first_turn_script(mock: &Mock) {
    mock.push(turn_start(1));
    mock.push(step_start(1, 1));
    mock.push(tool_call(
        1,
        1,
        "call-1",
        "builtin/run",
        r#"{"command":"pwd"}"#,
    ));
    mock.push(tool_result(1, 1, "call-1", "pwd\n/workspace"));
    mock.push(step_start(1, 2));
    mock.push(assistant(
        1,
        2,
        "all done",
        Some(TokenUsage {
            input: 100,
            output: 20,
            ..TokenUsage::default()
        }),
    ));
    mock.push(turn_end(1, TurnEndReason::Completed));
    mock.script(vec![
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::Delta("partial"),
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::End,
    ]);
}

/// A backend attached to the mock, having minted its conversation.
fn attached_backend(addr: std::net::SocketAddr) -> (GatewayBackend, SessionId) {
    let backend = GatewayBackend::connect(addr.port(), None).expect("the backend attaches");
    let session = backend.new_session().expect("the conversation mints");
    (backend, session)
}

/// Collect the stream a turn lands, on a thread of its own (the turn
/// call blocks through the backend's own runtime).
fn run_turn(
    backend: Arc<GatewayBackend>,
    session: &SessionId,
    text: &str,
    events: Arc<Mutex<Vec<StreamEvent>>>,
) -> std::thread::JoinHandle<Result<prax_tui::backend::TurnOutcome, String>> {
    let session = session.clone();
    let text = text.to_owned();
    std::thread::spawn(move || {
        backend.run_turn_streaming(&session, &text, &mut |event| {
            events.lock().expect("sink lock").push(event);
        })
    })
}

// ---------- the scenarios ----------

/// One streamed turn: the tool call lands when it is LEDGERED, its
/// result body fills mid-turn, the assistant text lands when its
/// message commits, the transient delta changes nothing, and the turn
/// settles with the driver-shaped report (final text, steps, settled
/// tool, usage).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_streamed_turn_lands_blocks_bodies_and_settlement() {
    let mock = Mock::new();
    first_turn_script(&mock);
    let (addr, _mock) = spawn_mock(mock).await;
    let (backend, session) = attached_backend(addr);
    let backend = Arc::new(backend);

    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let events = Arc::clone(&events);
            let session = session.clone();
            move || {
                backend.run_turn_streaming(&session, "run pwd", &mut |event| {
                    events.lock().expect("sink lock").push(event);
                })
            }
        }),
    )
    .await
    .expect("the turn settles, it does not hang")
    .expect("the turn thread joins")
    .expect("the turn succeeds");
    drop(backend);

    let events = events.lock().expect("sink lock").clone();
    assert_eq!(events.len(), 4, "every landing forwarded once: {events:?}");
    assert!(
        matches!(&events[0], StreamEvent::Block(prax_tui::blocks::Block::ToolCall { name, summary, body, .. })
            if name.as_str() == "builtin/run" && summary.contains("pwd") && body.is_empty()),
        "the tool call landed collapsed at ledger time: {events:?}"
    );
    assert!(
        matches!(&events[1], StreamEvent::ToolBody { nth: 0, body_tail }
            if body_tail.contains("pwd\n/workspace")),
        "the result body landed mid-turn: {events:?}"
    );
    assert!(
        matches!(&events[2], StreamEvent::Block(prax_tui::blocks::Block::Assistant(text))
            if text.as_str() == "all done"),
        "the assistant text landed at commit: {events:?}"
    );
    assert!(
        matches!(&events[3], StreamEvent::Block(prax_tui::blocks::Block::Note(note))
            if note.contains("settled")),
        "the stream closes with the settle note: {events:?}"
    );
    assert_eq!(outcome.final_text, "all done", "the report's final text");
    assert_eq!(outcome.steps, 2, "two scripted steps");
    assert_eq!(outcome.tools.len(), 1, "one settled tool");
    assert_eq!(outcome.tools[0].name, "builtin/run", "the settled name");
    assert!(
        outcome.tools[0].body.contains("pwd\n/workspace"),
        "the settled body carries the result text: {:?}",
        outcome.tools[0].body
    );
    assert_eq!(
        outcome.usage,
        Some(TokenUsage {
            input: 100,
            output: 20,
            ..TokenUsage::default()
        }),
        "the usage is the scripted one"
    );
    assert_eq!(outcome.todo, None, "the session never made a list");
}

/// `reopen` replays the persisted log as transcript blocks — tool
/// blocks carry their settled bodies — and restores the turn counter
/// and the task list. The transcript gets every block exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_replays_history_without_loss_or_duplication() {
    let mock = Mock::new();
    mock.push(user_message("xin chào"));
    mock.push(turn_start(1));
    mock.push(step_start(1, 1));
    mock.push(tool_call(
        1,
        1,
        "call-1",
        "builtin/run",
        r#"{"command":"ls"}"#,
    ));
    mock.push(tool_result(1, 1, "call-1", "src\nCargo.toml"));
    mock.push(assistant(1, 1, "chào bạn", None));
    mock.push(turn_end(1, TurnEndReason::Completed));
    mock.push(todo_event(&[
        ("một", TodoStatus::Completed),
        ("hai", TodoStatus::Pending),
    ]));
    // The durable session exists on the gateway (the bind needs it).
    let session_id = uuid::Uuid::new_v4();
    mock.sessions
        .lock()
        .expect("sessions lock")
        .push((session_id.to_string(), 1_000));
    let (addr, _mock) = spawn_mock(mock).await;
    let backend = GatewayBackend::connect(addr.port(), None).expect("the backend attaches");

    let session = SessionId(session_id);
    let replayed: prax_tui::backend::ReplayedConversation =
        backend.reopen(&session).expect("the session reopens");

    assert_eq!(
        replayed.blocks.len(),
        3,
        "user, tool call, assistant — no structural noise: {:?}",
        replayed.blocks
    );
    assert!(
        matches!(&replayed.blocks[0], prax_tui::blocks::Block::User(text) if text.as_str() == "xin chào"),
        "the user message replays: {:?}",
        replayed.blocks
    );
    match &replayed.blocks[1] {
        prax_tui::blocks::Block::ToolCall { name, body, .. } => {
            assert_eq!(name.as_str(), "builtin/run", "the replayed tool name");
            assert!(
                body.contains("src\nCargo.toml"),
                "the replayed tool body is filled from its result: {body:?}"
            );
        }
        other => panic!("block 1 is the tool call, got {other:?}"),
    }
    assert!(
        matches!(&replayed.blocks[2], prax_tui::blocks::Block::Assistant(text) if text.as_str() == "chào bạn"),
        "the assistant message replays: {:?}",
        replayed.blocks
    );
    assert_eq!(replayed.turns, 1, "the log holds one turn");
    assert_eq!(
        replayed.todo,
        Some((1, 2)),
        "the newest todo event is the session's list"
    );
}

/// The reopened session IS the conversation: reopen replays the
/// history AND binds an agent to the session, so the next turn runs
/// THERE (the log's second turn), `new_session` returns the reopened
/// id, and the stale frames the stream replays land nothing. Red
/// before the bind route: the backend refused the first turn on a
/// reopened session (the protocol gap the route closes).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reopened_session_continues_the_conversation() {
    let mock = Mock::new();
    let session_id = uuid::Uuid::new_v4();
    let session_str = session_id.to_string();
    // The durable session exists on the gateway, with one settled turn.
    mock.sessions
        .lock()
        .expect("sessions lock")
        .push((session_str.clone(), 1_000));
    mock.push(user_message("xin chào"));
    mock.push(turn_start(1));
    mock.push(assistant(1, 1, "chào bạn", None));
    mock.push(turn_end(1, TurnEndReason::Completed));
    // Turn two commits only once the bind lands (the gateway's driver
    // appends it when the bound agent first drives the session).
    *mock.bind_appends.lock().expect("bind appends lock") = vec![
        turn_start(2),
        assistant(2, 1, "tiếp nhé", None),
        turn_end(2, TurnEndReason::Completed),
    ];
    // The stream replays two STALE frames then the new turn: the
    // reopen cursor must dedupe the history away.
    mock.script(vec![
        Step::Replay(1),
        Step::Replay(3),
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::End,
    ]);
    let (addr, mock) = spawn_mock(mock).await;
    let backend =
        Arc::new(GatewayBackend::connect(addr.port(), None).expect("the backend attaches"));
    let session = SessionId(session_id);

    let replayed: prax_tui::backend::ReplayedConversation =
        backend.reopen(&session).expect("the session reopens");
    assert_eq!(replayed.turns, 1, "the log holds one turn");
    assert_eq!(
        replayed.blocks.len(),
        2,
        "user + assistant replayed: {:?}",
        replayed.blocks
    );

    // The first input continues THE conversation: a fresh agent was
    // never minted, and the turn lands in the reopened session.
    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let events = Arc::clone(&events);
            let session = session.clone();
            move || {
                backend.run_turn_streaming(&session, "tiếp", &mut |event| {
                    events.lock().expect("sink lock").push(event);
                })
            }
        }),
    )
    .await
    .expect("the continued turn settles, it does not hang")
    .expect("the turn thread joins")
    .expect("the reopened session runs the turn");
    let events = events.lock().expect("sink lock").clone();
    assert_eq!(
        events,
        vec![
            StreamEvent::Block(prax_tui::blocks::Block::Assistant("tiếp nhé".to_owned())),
            StreamEvent::Block(prax_tui::blocks::Block::Note("turn settled".to_owned())),
        ],
        "only turn two's facts landed — the stale frames deduped away: {events:?}"
    );
    assert_eq!(outcome.final_text, "tiếp nhé", "the continuation's text");

    // The reopened id IS the conversation: `new_session` returns it.
    let cached = backend.new_session().expect("the cache answers");
    drop(backend);
    assert_eq!(
        cached, session,
        "the reopened session stays the conversation"
    );

    // The gateway bound a SECOND agent to the FIRST session: the
    // mock's listing never grew past the one durable session.
    let agents = mock.agents.lock().expect("agents lock").clone();
    let bound = agents
        .iter()
        .find(|(_, sid)| *sid == session_str)
        .expect("an agent is bound to the reopened session");
    assert!(
        mock.submits
            .lock()
            .expect("submits lock")
            .contains(&bound.0),
        "the turn submitted through the BOUND agent"
    );
    let listed = mock.sessions.lock().expect("sessions lock").len();
    assert_eq!(listed, 1, "no second session was minted");
}

/// A `Gap` frame: the pump re-pages the missing range from the log and
/// applies it — every block lands exactly once, and the turn still
/// settles from the re-synced `turn/end`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gap_frame_resyncs_from_the_log_without_loss_or_duplication() {
    let mock = Mock::new();
    // The whole turn sits in the log; the stream delivers the first
    // three frames, then reports a gap, then closes.
    first_turn_log(&mock);
    mock.script(vec![
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::Gap {
            missed: 3,
            resume: 2,
        },
        Step::End,
    ]);
    let (addr, _mock) = spawn_mock(mock).await;
    let (backend, session) = attached_backend(addr);
    let backend = Arc::new(backend);

    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let events = Arc::clone(&events);
            let session = session.clone();
            move || {
                backend.run_turn_streaming(&session, "run pwd", &mut |event| {
                    events.lock().expect("sink lock").push(event);
                })
            }
        }),
    )
    .await
    .expect("the turn settles after the re-sync, it does not hang")
    .expect("the turn thread joins")
    .expect("the re-synced turn succeeds");
    drop(backend);

    let events = events.lock().expect("sink lock").clone();
    assert_eq!(
        events.len(),
        4,
        "the re-sync delivered exactly the missing landings: {events:?}"
    );
    assert!(
        matches!(&events[0], StreamEvent::Block(prax_tui::blocks::Block::ToolCall { name, .. })
            if name.as_str() == "builtin/run"),
        "the tool call landed once: {events:?}"
    );
    assert!(
        matches!(&events[1], StreamEvent::ToolBody { nth: 0, body_tail }
            if body_tail.contains("pwd\n/workspace")),
        "the live body landed from the re-sync: {events:?}"
    );
    assert!(
        matches!(&events[2], StreamEvent::Block(prax_tui::blocks::Block::Assistant(text))
            if text.as_str() == "all done"),
        "the text landed from the re-sync: {events:?}"
    );
    assert_eq!(outcome.final_text, "all done", "the turn settled honestly");
}

/// The scripted first turn, whole, into the log.
fn first_turn_log(mock: &Mock) {
    mock.push(turn_start(1));
    mock.push(step_start(1, 1));
    mock.push(tool_call(
        1,
        1,
        "call-1",
        "builtin/run",
        r#"{"command":"pwd"}"#,
    ));
    mock.push(tool_result(1, 1, "call-1", "pwd\n/workspace"));
    mock.push(step_start(1, 2));
    mock.push(assistant(1, 2, "all done", None));
    mock.push(turn_end(1, TurnEndReason::Completed));
}

/// Frames the client has already applied (the subscribe/read overlap)
/// are deduped by the cursor: a second turn on the same conversation
/// replays nothing old and lands only the new turn's facts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_frames_from_the_server_are_applied_once() {
    let mock = Mock::new();
    first_turn_log(&mock);
    mock.script(
        vec![Step::Committed; 7]
            .into_iter()
            .chain([Step::End])
            .collect::<Vec<_>>(),
    );
    let (addr, mock) = spawn_mock(mock).await;
    let (backend, session) = attached_backend(addr);
    let backend = Arc::new(backend);

    let first = Arc::new(Mutex::new(Vec::new()));
    tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let first = Arc::clone(&first);
            let session = session.clone();
            move || {
                backend.run_turn_streaming(&session, "run pwd", &mut |event| {
                    first.lock().expect("sink lock").push(event);
                })
            }
        }),
    )
    .await
    .expect("the first turn settles")
    .expect("the first turn thread joins")
    .expect("the first turn succeeds");

    // Turn two: the script replays two STALE frames first — the client
    // must skip them by cursor and land only the new turn.
    let first_len = first.lock().expect("sink lock").len();
    mock.push(turn_start(2));
    mock.push(step_start(2, 1));
    mock.push(assistant(2, 1, "second", None));
    mock.push(turn_end(2, TurnEndReason::Completed));
    mock.script(vec![
        Step::Replay(0),
        Step::Replay(4),
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::End,
    ]);

    let second = Arc::new(Mutex::new(Vec::new()));
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let second = Arc::clone(&second);
            let session = session.clone();
            move || {
                backend.run_turn_streaming(&session, "tiếp", &mut |event| {
                    second.lock().expect("sink lock").push(event);
                })
            }
        }),
    )
    .await
    .expect("the second turn settles")
    .expect("the second turn thread joins")
    .expect("the second turn succeeds");
    drop(backend);

    let second = second.lock().expect("sink lock").clone();
    assert_eq!(
        second,
        vec![
            StreamEvent::Block(prax_tui::blocks::Block::Assistant("second".to_owned())),
            StreamEvent::Block(prax_tui::blocks::Block::Note("turn settled".to_owned())),
        ],
        "the stale frames landed nothing; only turn two's facts: {second:?}"
    );
    assert_eq!(outcome.final_text, "second", "the new turn's text");
    let first = first.lock().expect("sink lock").len();
    assert_eq!(first, first_len, "the first turn's transcript is untouched");
}

/// Cancel reaches the agent THIS backend created (never a zero or
/// derived id), and the interrupted turn still settles the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_reaches_the_backend_agent_and_settles() {
    let mock = Mock::new();
    mock.push(turn_start(1));
    mock.push(step_start(1, 1));
    mock.push(tool_call(
        1,
        1,
        "call-1",
        "builtin/run",
        r#"{"command":"sleep"}"#,
    ));
    // The result only lands once the cancel route released the wait.
    mock.push(tool_result(1, 1, "call-1", "đã dừng"));
    mock.push(turn_end(1, TurnEndReason::Interrupted));
    mock.script(vec![
        Step::Committed,
        Step::Committed,
        Step::Committed,
        Step::WaitCancel,
        Step::Committed,
        Step::Committed,
        Step::End,
    ]);
    let (addr, mock) = spawn_mock(mock).await;
    let (backend, session) = attached_backend(addr);
    let created_agents = mock.agents.lock().expect("agents lock").clone();
    let backend = Arc::new(backend);

    let events = Arc::new(Mutex::new(Vec::new()));
    let turn = run_turn(
        Arc::clone(&backend),
        &session,
        "run sleep",
        Arc::clone(&events),
    );
    // Deterministic wait: the cancel fires once the turn was admitted
    // AND the tool block streamed (the pump is inside the scripted
    // wait).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (mock.submits.lock().expect("submits lock").is_empty()
        || events.lock().expect("sink lock").is_empty())
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    backend.cancel();

    let outcome = turn
        .join()
        .expect("the turn thread joins")
        .expect("the interrupted turn settles as a completed report");
    drop(backend);

    let hits = mock.cancel_hits.lock().expect("cancel lock");
    assert_eq!(
        hits.len(),
        1,
        "exactly one cancel POST, for this backend's agent: {hits:?}"
    );
    let created = &created_agents[0].0;
    assert_eq!(hits[0], *created, "the cancel names the created agent");
    assert_ne!(hits[0], uuid::Uuid::nil().to_string(), "never the zero id");
    assert_eq!(
        outcome.final_text, "",
        "the interrupted turn carries no final text"
    );
    let events = events.lock().expect("sink lock");
    assert!(
        events.iter().any(|event| matches!(event,
            StreamEvent::Block(prax_tui::blocks::Block::Note(note)) if note.contains("settled"))),
        "the interrupted turn settles the stream: {events:?}"
    );
}

/// Mode, trust, and the model label read GET /v1/mode: the untrusted
/// posture shows the restricted label, `/trust` lifts the report, and
/// a trusted switch updates the mode; untrusted switches refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_and_trust_flip_over_the_wire() {
    let mock = Mock::new();
    *mock.posture.lock().expect("posture lock") =
        ("restricted".to_owned(), false, "scripted-model".to_owned());
    let (addr, _mock) = spawn_mock(mock).await;
    let backend = GatewayBackend::connect(addr.port(), None).expect("the backend attaches");

    assert!(!backend.is_trusted(), "the attach posture reads untrusted");
    assert_eq!(
        backend.mode(),
        "chưa tin cậy",
        "the untrusted posture renders the restricted label"
    );
    assert_eq!(
        backend.label(),
        "scripted-model",
        "the model label is the gateway's route"
    );
    let refused = backend
        .set_mode("plan")
        .expect_err("an untrusted switch is refused");
    assert!(!refused.is_empty(), "the refusal carries a reason");

    let note = backend.trust_workspace().expect("the trust lifts");
    assert!(
        note.contains("tin cậy"),
        "the note confirms the lift: {note}"
    );
    assert!(
        note.contains("default"),
        "the note names the posture: {note}"
    );
    assert!(backend.is_trusted(), "the trust fact flipped");
    assert_eq!(
        backend.mode(),
        "default",
        "the mode report follows the lift"
    );

    let note = backend.set_mode("plan").expect("the trusted switch lands");
    assert!(
        note.contains("plan"),
        "the switch note names the mode: {note}"
    );
    assert_eq!(backend.mode(), "plan", "the mode report follows the switch");
}

/// An unreachable gateway: one readable error naming the address —
/// never a hang, never a silent fall-through.
#[tokio::test]
async fn an_unreachable_gateway_names_the_address() {
    // Reserve a port, then drop the listener: nothing answers there.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the probe binds");
    let port = listener.local_addr().expect("probe port").port();
    drop(listener);

    let error = tokio::task::spawn_blocking(move || GatewayBackend::connect(port, None))
        .await
        .expect("the connect thread joins")
        .expect_err("nothing listens on the dropped port");
    assert!(
        error.contains(&port.to_string()),
        "the error names the port: {error}"
    );
    assert!(
        error.contains("127.0.0.1"),
        "the error names the host: {error}"
    );
}

/// A refused token: one readable error — never a silent fall-through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_names_the_refusal() {
    let mut mock = Mock::new();
    mock.required_token = Some("right".to_owned());
    let (addr, _mock) = spawn_mock(mock).await;

    let error = tokio::task::spawn_blocking({
        let port = addr.port();
        move || GatewayBackend::connect(port, Some("wrong".to_owned()))
    })
    .await
    .expect("the connect thread joins")
    .expect_err("a wrong token is refused");
    assert!(
        error.contains("401"),
        "the refusal names the status: {error}"
    );

    let backend = tokio::task::spawn_blocking({
        let port = addr.port();
        move || GatewayBackend::connect(port, Some("right".to_owned()))
    })
    .await
    .expect("the connect thread joins")
    .expect("the right token attaches");
    drop(backend);
}

/// `/compact` and `/rewind` report the wire outcome; an unknown
/// session refuses honestly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_and_rewind_report_the_wire_outcome() {
    let (addr, _mock) = spawn_mock(Mock::new()).await;
    let (backend, session) = attached_backend(addr);

    let note = backend
        .compact_session(&session)
        .expect("the compaction lands");
    assert!(
        note.starts_with("đã nén ngữ cảnh ("),
        "the note is the Vietnamese compaction line: {note}"
    );
    assert!(
        note.contains("log không bị xoá"),
        "the note keeps the full line: {note}"
    );

    let note = backend.rewind_latest(&session).expect("the rewind lands");
    assert_eq!(
        note, "rewound: src/main.rs",
        "the rewind note passes through"
    );
}

/// `/session` forgets the cached conversation: the next conversation is
/// a genuinely new durable session, and it stays cached afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_conversation_mints_a_second_session() {
    let (addr, _mock) = spawn_mock(Mock::new()).await;
    let backend = GatewayBackend::connect(addr.port(), None).expect("the backend attaches");

    let first = backend.new_session().expect("the first conversation mints");
    let second = backend.new_conversation().expect("the second mints");
    assert_ne!(first, second, "a new conversation is a new session");
    let again = backend.new_session().expect("the cache answers");
    assert_eq!(again, second, "the cached conversation is returned");
}

/// `--continue` resolves to the most recently modified session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_continue_picks_the_most_recent_session() {
    let mock = Mock::new();
    let (addr, mock) = spawn_mock(mock).await;
    // Two sessions registered directly in the listing, distinct mtimes.
    let old = uuid::Uuid::new_v4().to_string();
    let new = uuid::Uuid::new_v4().to_string();
    mock.sessions
        .lock()
        .expect("sessions lock")
        .extend([(old, 1_000), (new.clone(), 2_000)]);
    let backend = GatewayBackend::connect(addr.port(), None).expect("the backend attaches");

    let (session, _replayed) = backend
        .resolve_resume(Resume::Continue)
        .expect("the continue resolves")
        .expect("a continue always names a session here");
    assert_eq!(session.0.to_string(), new, "the newest session wins");
}

/// A turn the gateway admits but whose driver fails BEFORE any turn
/// starts surfaces the gateway's failed-turn note as a readable error
/// — the stream ends, never a hang.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_turn_failure_note_surfaces_as_an_error() {
    let mock = Mock::new();
    mock.push(system_message("turn failed: model unavailable"));
    mock.script(vec![Step::Committed, Step::End]);
    let (addr, _mock) = spawn_mock(mock).await;
    let (backend, session) = attached_backend(addr);
    let backend = Arc::new(backend);

    let error = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking({
            let backend = Arc::clone(&backend);
            let session = session.clone();
            move || backend.run_turn_streaming(&session, "chạy", &mut |_: StreamEvent| {})
        }),
    )
    .await
    .expect("the failed turn surfaces, it does not hang")
    .expect("the turn thread joins")
    .expect_err("a pre-turn failure is an error");
    drop(backend);
    assert!(
        error.contains("turn failed"),
        "the error carries the gateway's note: {error}"
    );
}
