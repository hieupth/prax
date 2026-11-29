//! The gateway client backend: where turns run over the frontend
//! gateway. HTTP for the commands, SSE for the event stream — no
//! engine call anywhere in this crate.

use std::sync::Mutex;
use std::sync::MutexGuard;

use futures_util::StreamExt as _;

use prax_contract::llm::TokenUsage;
use prax_contract::session::SessionEvent;
use prax_contract::session::SessionEventData;
use prax_contract::session::SessionId;
use prax_contract::session::TodoStatus;
use prax_contract::session::TurnId;
use prax_contract::tool::ToolCallId;
use prax_gateway_client::GatewayClient;
use prax_gateway_client::GatewayError;
use prax_gateway_client::GatewayEvent;
use prax_gateway_client::ModeState;

use crate::backend::ChatBackend;
use crate::backend::ReplayedConversation;
use crate::backend::SettledTool;
use crate::backend::StreamEvent;
use crate::backend::TurnOutcome;
use crate::backend::UNTRUSTED_MODE_LABEL;
use crate::backend::content_text;
use crate::backend::replay_blocks;
use crate::backend::summarize_arguments;
use crate::backend::tool_body;
use crate::blocks::Block;

/// Page size for the stored-events reads (`events.json`): the same
/// default the gateway serves, so a long log pages without a giant
/// response.
const EVENT_PAGE_LIMIT: usize = 200;

/// Where a conversation starts for a client attaching to a gateway.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Resume {
    /// A fresh conversation (no flag).
    Fresh,
    /// `--continue`: reopen the most recently modified durable session.
    Continue,
    /// `--resume <id>`: reopen exactly that session.
    Session(SessionId),
}

/// The backend's shared state. The turn worker and the UI thread both
/// hold `&self`, so everything mutable sits behind one lock; no lock is
/// ever held across an await.
#[derive(Debug)]
struct State {
    /// The conversation turns run through: the agent this backend
    /// minted OR bound to a reopened session, and the durable session
    /// they drive.
    conversation: Option<Conversation>,
    /// The last committed seq the transcript has applied, across
    /// reopen replay and streamed turns: the dedupe cursor and the
    /// SSE resume point.
    cursor: Option<u64>,
    /// The gateway's live posture, refreshed at attach and after every
    /// switch or trust (`GET /v1/mode`).
    posture: ModeState,
    /// The session's task list as the newest `todo` event holds it.
    todo: Option<(usize, usize)>,
}

/// The agent/session pair one conversation runs through: turns are
/// submitted to the AGENT, and the gateway resolves the session from
/// the agent's registry entry.
#[derive(Debug)]
struct Conversation {
    /// The agent id this backend created (the cancel target — never a
    /// zero or derived id).
    agent: String,
    /// The durable session the agent's turns append to.
    session: SessionId,
}

/// The [`ChatBackend`] over a running frontend gateway: HTTP for the
/// commands, SSE for the event stream. The UI stays byte-identical to
/// the in-process backend it replaces.
///
/// The backend owns a small tokio runtime; the blocking [`ChatBackend`]
/// methods bridge onto it through `block_in_place`, so the UI thread
/// never drives the network itself and a cancel can run while a turn
/// streams.
#[derive(Debug)]
pub struct GatewayBackend {
    /// The typed client doing the HTTP+SSE work.
    client: GatewayClient,
    /// The backend's own runtime (one worker; all waits are I/O).
    /// `ManuallyDrop` because the drop path differs from the plain
    /// one — see the `Drop` impl.
    rt: std::mem::ManuallyDrop<tokio::runtime::Runtime>,
    state: Mutex<State>,
}

impl Drop for GatewayBackend {
    fn drop(&mut self) {
        // The runtime must not block on its way out: a host may drop
        // the backend from inside an async context (an async test
        // does), where plain `Drop for Runtime` panics. Nothing is in
        // flight here — the turn worker joins before the backend goes.
        // SAFETY: this is the struct's own Drop, taking the runtime
        // out exactly once; nothing can read the field afterwards.
        let rt = unsafe { std::mem::ManuallyDrop::take(&mut self.rt) };
        rt.shutdown_background();
    }
}

impl GatewayBackend {
    /// Attach to the gateway at `http://127.0.0.1:{port}`, presenting
    /// `token` as the bearer credential, and read the live posture
    /// (`GET /v1/mode`) so the status line's first frame is the
    /// gateway's truth.
    ///
    /// # Errors
    ///
    /// The gateway is unreachable, refused the token, or refused the
    /// posture read — one human-readable line naming the address.
    pub fn connect(port: u16, token: Option<String>) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| format!("the async runtime failed to start: {error}"))?;
        let client = GatewayClient::at_loopback(port, token);
        let posture = tokio::task::block_in_place(|| rt.block_on(client.get_mode()))
            .map_err(|error| attach_error(&error, port))?;
        Ok(Self {
            client,
            rt: std::mem::ManuallyDrop::new(rt),
            state: Mutex::new(State {
                conversation: None,
                cursor: None,
                posture,
                todo: None,
            }),
        })
    }

    /// The state lock, or the honest refusal. No lock is held across an
    /// await, so poisoning means a panic while holding it — a bug this
    /// backend cannot recover from.
    ///
    /// # Errors
    ///
    /// The state lock is poisoned.
    fn lock(&self) -> Result<MutexGuard<'_, State>, String> {
        self.state
            .lock()
            .map_err(|_| "backend state lock poisoned".to_owned())
    }

    /// Reopen a durable session as THE conversation: its stored events
    /// page in from the gateway and replay as transcript blocks, and a
    /// NEW agent binds to the session (`POST /v1/sessions/{id}/agents`)
    /// so the next streamed turn appends THERE and
    /// [`ChatBackend::new_session`] returns the reopened id — the
    /// durable continuation, not a fork. The reopen cursor and the
    /// task list carry into the backend state so that turn dedupes
    /// against exactly what the transcript shows.
    ///
    /// # Errors
    ///
    /// The session is unknown to the gateway, a page refused, the
    /// agent bind refused, or the state lock is poisoned —
    /// human-readable.
    pub fn reopen(&self, session: &SessionId) -> Result<ReplayedConversation, String> {
        let events =
            tokio::task::block_in_place(|| self.rt.block_on(self.page_events(session, None)))?;
        let turns = u64::try_from(
            events
                .iter()
                .filter(|event| matches!(event.data, SessionEventData::TurnStart { .. }))
                .count(),
        )
        .unwrap_or(u64::MAX);
        let todo = todo_state(&events);
        let agent = tokio::task::block_in_place(|| {
            self.rt
                .block_on(self.client.create_agent_for(&session.0.to_string()))
        })
        .map_err(|error| format!("cannot bind an agent to the reopened session: {error}"))?;
        let mut state = self.lock()?;
        state.cursor = events.last().map(|event| event.seq.0);
        state.todo = todo;
        state.conversation = Some(Conversation {
            agent,
            session: session.clone(),
        });
        Ok(ReplayedConversation {
            blocks: replay_blocks(&events),
            turns,
            todo,
        })
    }

    /// Resolve a [`Resume`] into the session to attach to, replaying
    /// its history. `Resume::Fresh` attaches to nothing yet (the first
    /// turn mints the conversation).
    ///
    /// # Errors
    ///
    /// `--continue` with an empty session listing, an unparseable id
    /// from the gateway, or whatever [`GatewayBackend::reopen`]
    /// refuses — human-readable.
    pub fn resolve_resume(
        &self,
        resume: Resume,
    ) -> Result<Option<(SessionId, ReplayedConversation)>, String> {
        match resume {
            Resume::Fresh => Ok(None),
            Resume::Continue => {
                let sessions =
                    tokio::task::block_in_place(|| self.rt.block_on(self.client.recent_sessions()))
                        .map_err(|error| format!("cannot list the gateway's sessions: {error}"))?;
                let latest = sessions
                    .first()
                    .ok_or_else(|| "no previous session to continue".to_owned())?;
                let id = session_id_of(&latest.id)?;
                let replayed = self.reopen(&id)?;
                Ok(Some((id, replayed)))
            }
            Resume::Session(id) => {
                let replayed = self.reopen(&id)?;
                Ok(Some((id, replayed)))
            }
        }
    }

    /// Mint the conversation: an agent (with the gateway's fresh
    /// session), resolved to its session id through the status route.
    async fn mint_conversation(&self) -> Result<Conversation, String> {
        let agent = self
            .client
            .create_agent()
            .await
            .map_err(|error| format!("agent creation failed: {error}"))?;
        let status = self
            .client
            .agent_status(&agent)
            .await
            .map_err(|error| format!("cannot read the new agent's session: {error}"))?;
        let session = session_id_of(&status.session_id)?;
        Ok(Conversation { agent, session })
    }

    /// Page the session's stored events from `start` (the whole log
    /// when `None`) until the gateway says the page is the last.
    async fn page_events(
        &self,
        session: &SessionId,
        start: Option<u64>,
    ) -> Result<Vec<SessionEvent>, String> {
        let named = session.0.to_string();
        let mut events = Vec::new();
        let mut after = start;
        loop {
            let page = self
                .client
                .session_events_json(&named, after, Some(EVENT_PAGE_LIMIT))
                .await
                .map_err(|error| format!("cannot read session {named}: {error}"))?;
            let last = page.events.last().map(|event| event.seq.0);
            events.extend(page.events);
            if !page.has_more {
                return Ok(events);
            }
            // `after = <last returned seq>` is the gateway's gap-free
            // cursor; a page that advanced nothing cannot have a next.
            let Some(seq) = last else {
                return Ok(events);
            };
            after = Some(seq);
        }
    }

    /// Pump one turn: submit, subscribe from the cursor, and apply
    /// committed events until the turn settles. A gap re-pages the
    /// missing range from the log and re-subscribes.
    async fn drive_turn(
        &self,
        session: &SessionId,
        cursor: Option<u64>,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<(TurnOutcome, Option<u64>), String> {
        let named = session.0.to_string();
        let todo = self
            .state
            .lock()
            .map_or_else(|_| todo_state(&[]), |state| state.todo);
        let mut pump = TurnPump::new(todo);
        let mut cursor = cursor;
        let mut stream = self
            .client
            .subscribe(&named, cursor)
            .await
            .map_err(|error| format!("cannot follow the session's events: {error}"))?;
        loop {
            match stream.next().await {
                Some(Ok(GatewayEvent::Committed(event))) => {
                    if cursor.is_some_and(|seen| event.seq.0 <= seen) {
                        continue; // the subscribe/read overlap; already applied
                    }
                    cursor = Some(event.seq.0);
                    match pump.apply(event.data, sink) {
                        Applied::Continued => {}
                        Applied::Failed(reason) => return Err(reason),
                        Applied::Settled => return Ok((pump.outcome(), cursor)),
                    }
                }
                Some(Ok(GatewayEvent::Gap { .. })) => {
                    // The live feed lost buffered events; the durable
                    // log still holds them. Re-page from the applied
                    // cursor — no lost block, no duplicated block.
                    let missed = self
                        .page_events(session, cursor)
                        .await
                        .map_err(|error| format!("cannot re-sync after the gap: {error}"))?;
                    for event in missed {
                        if cursor.is_some_and(|seen| event.seq.0 <= seen) {
                            continue;
                        }
                        cursor = Some(event.seq.0);
                        match pump.apply(event.data, sink) {
                            Applied::Continued => {}
                            Applied::Failed(reason) => return Err(reason),
                            Applied::Settled => return Ok((pump.outcome(), cursor)),
                        }
                    }
                    // Not settled by the re-page: re-follow the live feed.
                    stream = self
                        .client
                        .subscribe(&named, cursor)
                        .await
                        .map_err(|error| {
                            format!("cannot re-follow the session's events: {error}")
                        })?;
                }
                // A frame the transcript does not consume: a transient
                // delta (lossy by design — the committed
                // `assistant/message` is the authoritative settle), a
                // frame this build cannot classify (a newer gateway's
                // tag), or any future frame shape the `#[non_exhaustive]`
                // enum grows. Never a failure.
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("the event stream failed: {error}")),
                None => return Err("the event stream closed before the turn settled".to_owned()),
            }
        }
    }
}

/// Map an attach failure to one readable line naming the address.
fn attach_error(error: &GatewayError, port: u16) -> String {
    match error {
        GatewayError::Transport(cause) => {
            format!("cannot reach the gateway at http://127.0.0.1:{port}: {cause}")
        }
        GatewayError::Api { status: 401, body } => {
            format!("the gateway refused the bearer token (HTTP 401): {body}")
        }
        GatewayError::Api { status, body } => {
            format!("the gateway refused the posture read (HTTP {status}): {body}")
        }
        GatewayError::Wire(reason) => {
            format!("the gateway's posture read was malformed: {reason}")
        }
        other => format!("the gateway refused the attach: {other}"),
    }
}

/// Parse a session id the gateway named (the wire ids are uuids).
fn session_id_of(raw: &str) -> Result<SessionId, String> {
    uuid::Uuid::parse_str(raw)
        .map(SessionId)
        .map_err(|error| format!("the gateway named a non-uuid session {raw}: {error}"))
}

/// The session's task list (completed, total) from the NEWEST `todo`
/// event; `None` while the log never made a list.
fn todo_state(events: &[SessionEvent]) -> Option<(usize, usize)> {
    events.iter().rev().find_map(|event| match &event.data {
        SessionEventData::Todo(list) => {
            let total = list.items.len();
            let done = list
                .items
                .iter()
                .filter(|item| item.status == TodoStatus::Completed)
                .count();
            Some((done, total))
        }
        _ => None,
    })
}

impl ChatBackend for GatewayBackend {
    fn new_session(&self) -> Result<SessionId, String> {
        if let Some(conversation) = self.lock()?.conversation.as_ref() {
            return Ok(conversation.session.clone());
        }
        let conversation =
            tokio::task::block_in_place(|| self.rt.block_on(self.mint_conversation()))?;
        let session = conversation.session.clone();
        self.lock()?.conversation = Some(conversation);
        Ok(session)
    }

    fn new_conversation(&self) -> Result<SessionId, String> {
        {
            let mut state = self.lock()?;
            state.conversation = None;
            state.cursor = None;
            state.todo = None;
        }
        self.new_session()
    }

    fn compact_session(&self, session: &SessionId) -> Result<String, String> {
        let compaction = tokio::task::block_in_place(|| {
            self.rt
                .block_on(self.client.compact(&session.0.to_string()))
        })
        .map_err(|error| error.to_string())?;
        Ok(format!(
            "đã nén ngữ cảnh ({compaction}) — tin nhắn cũ nằm trong tóm tắt, log không bị xoá"
        ))
    }

    /// The tracked posture: the gateway's mode name once trusted, the
    /// restricted label until then — the trust fact governs, exactly
    /// like the in-process backend's status line did.
    ///
    /// # Panics
    ///
    /// Panics if the state lock is poisoned (a panic held it).
    fn mode(&self) -> String {
        let state = self.state.lock().expect("posture lock poisoned");
        if state.posture.trusted {
            state.posture.mode.clone()
        } else {
            UNTRUSTED_MODE_LABEL.to_owned()
        }
    }

    /// The gateway's trust fact, read at attach and refreshed after
    /// every switch or trust.
    ///
    /// # Panics
    ///
    /// Panics if the state lock is poisoned (a panic held it).
    fn is_trusted(&self) -> bool {
        self.state
            .lock()
            .expect("posture lock poisoned")
            .posture
            .trusted
    }

    /// Switch the posture through `POST /v1/mode`, then re-read
    /// `GET /v1/mode` so the cache cannot disagree with the gateway.
    ///
    /// # Errors
    ///
    /// The gateway refused the switch (untrusted workspace, unknown
    /// mode, no switch wired) — human-readable, and nothing changed.
    ///
    /// # Panics
    ///
    /// Panics if the state lock is poisoned (a panic held it).
    fn set_mode(&self, mode: &str) -> Result<String, String> {
        let posture = tokio::task::block_in_place(|| {
            self.rt.block_on(async {
                self.client.set_mode(mode).await?;
                self.client.get_mode().await
            })
        })
        .map_err(|error| error.to_string())?;
        self.state.lock().expect("posture lock poisoned").posture = posture;
        Ok(format!("đã chuyển chế độ quyền: {mode}"))
    }

    /// Trust the workspace through `POST /v1/trust`, then re-read the
    /// posture: the lift's confirmation names the posture the gateway
    /// now carries.
    ///
    /// # Errors
    ///
    /// The gateway refused the lift (no trust seam wired, or the
    /// record write failed) — human-readable, and nothing changed.
    ///
    /// # Panics
    ///
    /// Panics if the state lock is poisoned (a panic held it).
    fn trust_workspace(&self) -> Result<String, String> {
        let (posture, mode_state) = tokio::task::block_in_place(|| {
            self.rt.block_on(async {
                let posture = self.client.trust_workspace().await?;
                let mode_state = self.client.get_mode().await?;
                Ok::<_, GatewayError>((posture, mode_state))
            })
        })
        .map_err(|error| error.to_string())?;
        self.state.lock().expect("posture lock poisoned").posture = mode_state;
        Ok(format!(
            "đã tin cậy workspace này — chế độ quyền: {posture} \
             (MCP server và hook bị giữ lại trong prax.toml sẽ có hiệu \
             lực từ lần khởi động kế tiếp)"
        ))
    }

    fn rewind_latest(&self, session: &SessionId) -> Result<String, String> {
        tokio::task::block_in_place(|| self.rt.block_on(self.client.rewind(&session.0.to_string())))
            .map_err(|error| error.to_string())
    }

    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(Block) + Send),
    ) -> Result<TurnOutcome, String> {
        self.run_turn_streaming(session, text, &mut |event| {
            if let StreamEvent::Block(block) = event {
                sink(block);
            }
        })
    }

    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        let (agent, cursor) = {
            let state = self.lock()?;
            match state.conversation.as_ref() {
                Some(conversation) if conversation.session == *session => {
                    (conversation.agent.clone(), state.cursor)
                }
                // Any other session: this backend never had it.
                _ => return Err("no conversation: the backend has no minted session".to_owned()),
            }
        };
        // Idempotent admission: a fresh command id per turn, so a
        // retried submit never double-runs.
        let command_id = uuid::Uuid::new_v4().to_string();
        let (outcome, cursor) = tokio::task::block_in_place(|| {
            self.rt.block_on(async {
                let _receipt = self
                    .client
                    .submit_message(&agent, &command_id, text)
                    .await
                    .map_err(|error| format!("the gateway refused the message: {error}"))?;
                self.drive_turn(session, cursor, sink).await
            })
        })?;
        if let Ok(mut state) = self.state.lock() {
            state.cursor = cursor;
            state.todo = outcome.todo;
        }
        Ok(outcome)
    }

    /// Cancel the in-flight turn of the agent THIS backend created —
    /// best effort: a cancel racing the admission window reads
    /// `cancelled: false` and the turn runs on.
    fn cancel(&self) {
        let conversation = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            state.conversation.as_ref().map(|c| c.agent.clone())
        };
        let Some(agent) = conversation else {
            return;
        };
        let _ = tokio::task::block_in_place(|| self.rt.block_on(self.client.cancel_turn(&agent)));
    }

    /// The gateway's resolved model route, read at attach.
    ///
    /// # Panics
    ///
    /// Panics if the state lock is poisoned (a panic held it).
    fn label(&self) -> String {
        self.state
            .lock()
            .expect("posture lock poisoned")
            .posture
            .model
            .clone()
    }
}

/// What one committed event did to the pump.
enum Applied {
    /// The pump keeps consuming.
    Continued,
    /// The gateway ledgered a failed-turn note before any turn
    /// started: the submission died — surface it.
    Failed(String),
    /// The turn settled.
    Settled,
}

/// One streamed turn's accumulator: the transcript blocks forward as
/// committed events land, and the settled report assembles from the
/// same facts (the driver-report projection, wire edition).
struct TurnPump {
    /// The turn this pump follows: the first `turn/start` after the
    /// submission. Events of other turns (a crash repair settling a
    /// stranded one) land before it and count for nothing.
    turn: Option<TurnId>,
    /// This turn's tool calls in ledger order — the ordinal map the
    /// live `ToolBody` fills read through.
    calls: Vec<ToolCallId>,
    /// Ledgered (call, name) pairs, for the settled report.
    names: Vec<(ToolCallId, String)>,
    /// Settled (call, body) pairs, for the settled report.
    bodies: Vec<(ToolCallId, String)>,
    /// The latest committed assistant text of the turn.
    final_text: String,
    /// Step starts of the turn (the driver's step count).
    steps: usize,
    /// The turn's usage, summed over its committed messages.
    usage: Option<TokenUsage>,
    /// The session's task list as the newest todo event holds it.
    todo: Option<(usize, usize)>,
}

impl TurnPump {
    fn new(todo: Option<(usize, usize)>) -> Self {
        Self {
            turn: None,
            calls: Vec::new(),
            names: Vec::new(),
            bodies: Vec::new(),
            final_text: String::new(),
            steps: 0,
            usage: None,
            todo,
        }
    }

    /// Apply one committed event; blocks and live bodies forward to
    /// `sink` as they land.
    fn apply(
        &mut self,
        data: SessionEventData,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Applied {
        match data {
            SessionEventData::TurnStart { turn } => {
                // The first start after the submission is this turn's.
                if self.turn.is_none() {
                    self.turn = Some(turn);
                }
                Applied::Continued
            }
            SessionEventData::TurnEnd { turn, .. } if Some(turn) == self.turn => {
                sink(StreamEvent::Block(Block::Note("turn settled".to_owned())));
                Applied::Settled
            }
            SessionEventData::StepStart { turn, .. } if Some(turn) == self.turn => {
                self.steps += 1;
                Applied::Continued
            }
            SessionEventData::AssistantMessage {
                turn,
                content,
                usage,
                ..
            } if Some(turn) == self.turn => {
                // The last committed message before the settle is the
                // final text; each message lands as its own block, the
                // same granularity the driver streamed at.
                self.final_text = content_text(&content);
                merge_usage(&mut self.usage, usage);
                if !self.final_text.is_empty() {
                    sink(StreamEvent::Block(Block::Assistant(
                        self.final_text.clone(),
                    )));
                }
                Applied::Continued
            }
            SessionEventData::ToolCall {
                turn,
                call,
                name,
                arguments,
                ..
            } if Some(turn) == self.turn => {
                // Ledger order in both vectors, so the settled report
                // pairs in the order the blocks streamed.
                self.names.push((call.clone(), name.clone()));
                self.calls.push(call);
                sink(StreamEvent::Block(Block::ToolCall {
                    name,
                    summary: summarize_arguments(&arguments),
                    body: String::new(),
                    expanded: false,
                }));
                Applied::Continued
            }
            SessionEventData::ToolResult {
                turn,
                call,
                outcome,
                ..
            } if Some(turn) == self.turn => {
                let body = tool_body(outcome);
                if let Some(nth) = self.calls.iter().position(|seen| *seen == call) {
                    sink(StreamEvent::ToolBody {
                        nth,
                        body_tail: body.clone(),
                    });
                }
                self.bodies.push((call, body));
                Applied::Continued
            }
            // The gateway ledgers this note when the driver failed
            // BEFORE any turn started — the submission died.
            SessionEventData::SystemMessage { message, .. } if self.turn.is_none() => {
                Applied::Failed(message)
            }
            // A mid-turn note is transcript content.
            SessionEventData::SystemMessage { message, .. } => {
                sink(StreamEvent::Block(Block::Note(message)));
                Applied::Continued
            }
            SessionEventData::Todo(list) => {
                let total = list.items.len();
                let done = list
                    .items
                    .iter()
                    .filter(|item| item.status == TodoStatus::Completed)
                    .count();
                self.todo = Some((done, total));
                Applied::Continued
            }
            // Turn brackets of other turns (a crash repair settling a
            // stranded one), step ends, compaction markers, ledger
            // records, approval bookkeeping: the transcript is the
            // conversation, not the bookkeeping.
            _ => Applied::Continued,
        }
    }

    /// The settled report: final text, steps, the turn's settled tools
    /// in ledger order, the summed usage, the task list.
    fn outcome(&self) -> TurnOutcome {
        let tools = self
            .names
            .iter()
            .filter_map(|(call, name)| {
                self.bodies
                    .iter()
                    .find(|(settled, _)| settled == call)
                    .map(|(_, body)| SettledTool {
                        name: name.clone(),
                        body: body.clone(),
                    })
            })
            .collect();
        TurnOutcome {
            final_text: self.final_text.clone(),
            steps: self.steps,
            tools,
            usage: self.usage,
            todo: self.todo,
        }
    }
}

/// Sum a provider usage report into the running total. The optional
/// cache/reasoning fields keep whichever side reported them; two
/// reported sides sum.
fn merge_usage(total: &mut Option<TokenUsage>, add: Option<TokenUsage>) {
    let Some(add) = add else {
        return;
    };
    let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (only, None) | (None, only) => only,
    };
    match total {
        Some(total) => {
            total.input = total.input.saturating_add(add.input);
            total.output = total.output.saturating_add(add.output);
            total.cache_read = sum(total.cache_read, add.cache_read);
            total.cache_write = sum(total.cache_write, add.cache_write);
            total.reasoning = sum(total.reasoning, add.reasoning);
        }
        None => *total = Some(add),
    }
}
