//! The approval bridge's terminal states and the SSE catch-up seam,
//! over the CONTRACT seams only: a fake registry/driver sit underneath
//! the gateway state, and a scripted `SessionLog` reproduces the exact
//! subscribe/read race no real fixture can time deterministically.
//!
//! This file is its own test PROCESS (cargo compiles every integration
//! file separately): the approval-TTL env override used by the timeout
//! test cannot leak into sibling test binaries.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::serve;
use futures_util::StreamExt;
use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Decision};
use prax_contract::auth::PrincipalId;
use prax_contract::session::{
    Admission, AdmittedCommand, AgentEntry, AgentId, AgentRegistry, AssistantDelta, OperationId,
    Projection, RegistryError, SessionError, SessionEvent, SessionEventData, SessionHandle,
    SessionId, SessionLog, SessionSeq, SessionStore, Timestamp, TurnId,
};
use prax_contract::turn::{TurnDriver, TurnError, TurnEvent, TurnReport};
use prax_frontend_gateway::http::router;
use prax_frontend_gateway::state::GatewayState;
use prax_sessions::core::{InMemorySink, SessionCore};

/// A registry that refuses everything: the approval bridge and the SSE
/// seam never touch it, and a refused call would be loud, not silent.
struct ErrRegistry;

impl AgentRegistry for ErrRegistry {
    fn create(
        &self,
        _principal: PrincipalId,
        _now: Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    fn get(&self, _agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    fn submit(&self, _command: AdmittedCommand) -> Result<Admission, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }
}

/// A driver the tests never drive.
struct SettlingDriver;

impl TurnDriver for SettlingDriver {
    fn run_turn<'a>(
        &'a self,
        _agent: AgentId,
        _session: &'a SessionId,
        _user_text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(TurnReport {
                turn: TurnId(1),
                steps: 0,
                final_text: String::new(),
                hit_step_limit: false,
                usage: None,
            })
        })
    }

    fn run_turn_with_sink<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
        _sink: &'a mut (dyn FnMut(TurnEvent) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
        self.run_turn(agent, session, user_text)
    }

    fn resume<'a>(
        &'a self,
        _agent: AgentId,
        _session: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<TurnReport>, TurnError>> + Send + 'a>> {
        Box::pin(async move { Ok(None) })
    }

    fn cancel_turn(&self, _agent: &AgentId) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Round 3 (b): expired and timed-out bridges must leave the pending view
// ---------------------------------------------------------------------------

/// Round 3 (b): a bridge whose answer window closed is durably DENIED,
/// yet only `respond` and turn-cancel removed map entries — a timed-out
/// approval was advertised by `/v1/approvals/pending` forever. The
/// snapshot must not render it (the notice's expiry has passed while
/// the bridge still waits), and once the window closes the entry must
/// be gone for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_and_timed_out_bridges_leave_the_pending_view() {
    // SAFETY: this is the only test in this binary that touches the
    // environment; the override is the declared mechanism for tests
    // that cannot wait out the 5-minute default, and it is removed
    // before returning.
    unsafe { std::env::set_var("PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS", "1") };

    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let state = Arc::new(GatewayState::new(
        sessions,
        Arc::new(ErrRegistry),
        Arc::new(SettlingDriver),
        None,
    ));
    let decider = state.decider_bridge();
    let ask = ApprovalAsk {
        session: SessionId(uuid::Uuid::new_v4()),
        operation_hash: "0123456789abcdef".to_owned(),
        summary: "run echo".to_owned(),
        expires_at: prax_contract::session::now_millis().0.saturating_sub(1_000),
        scope: "echo".to_owned(),
        risk: prax_contract::approval::Risk::Low,
    };

    let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
    let bridge = std::thread::spawn(move || {
        let decision = decider.decide(&ask);
        let _ = decision_tx.send(decision);
    });

    // Phase A: the bridge still waits (the entry sits in the map), but
    // the ask expired before it was answerable — the snapshot must not
    // advertise it as pending.
    let deadline = std::time::Instant::now() + Duration::from_millis(700);
    let mut seen = false;
    while std::time::Instant::now() < deadline {
        if !state.pending_approvals().is_empty() {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !seen,
        "an expired ask must not render as pending while its bridge waits"
    );

    // Phase B: the window closed unanswered — the bridge is durably
    // denied, and the entry must be gone from the snapshot for good.
    let decision = tokio::time::timeout(Duration::from_secs(5), decision_rx)
        .await
        .expect("the bridge settles once its TTL passes")
        .expect("the bridge thread reports its decision");
    assert_eq!(
        decision,
        Decision::Reject,
        "an unanswered window is a denial"
    );
    assert!(
        state.pending_approvals().is_empty(),
        "a timed-out (durably denied) approval must drop off the pending view"
    );

    bridge.join().expect("the bridge thread joins");
    // SAFETY: see the set_var note above.
    unsafe { std::env::remove_var("PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS") };
}

// ---------------------------------------------------------------------------
// Round 3 (c): the SSE catch-up race
// ---------------------------------------------------------------------------

/// The committed log of one session with a scripted subscribe hook:
/// subscribing commits one more event, reproducing exactly the window
/// the handler used to lose events in (read the log, then subscribe —
/// a commit between the two calls landed in neither). Subscribing
/// BEFORE committing is what makes the event land in the live buffer.
struct RaceLog {
    session: SessionId,
    state: Mutex<LogState>,
    events_tx: tokio::sync::broadcast::Sender<SessionEvent>,
    deltas_tx: tokio::sync::broadcast::Sender<AssistantDelta>,
}

struct LogState {
    events: Vec<SessionEvent>,
    next_seq: u64,
    race_committed: bool,
}

impl RaceLog {
    fn new() -> Arc<Self> {
        let (events_tx, _) = tokio::sync::broadcast::channel(64);
        let (deltas_tx, _) = tokio::sync::broadcast::channel(16);
        let log = Arc::new(Self {
            session: SessionId(uuid::Uuid::new_v4()),
            state: Mutex::new(LogState {
                events: Vec::new(),
                next_seq: 1,
                race_committed: false,
            }),
            events_tx,
            deltas_tx,
        });
        log.commit(SessionEventData::TurnStart { turn: TurnId(1) });
        log
    }

    /// Commit one event: seq assigned, ledgered, published.
    fn commit(&self, data: SessionEventData) -> SessionEvent {
        let mut state = self.state.lock().expect("race log lock poisoned");
        let event = SessionEvent {
            seq: SessionSeq(state.next_seq),
            time: prax_contract::session::now_millis(),
            data,
        };
        state.next_seq += 1;
        state.events.push(event.clone());
        drop(state);
        // No subscriber yet is normal for the seed event.
        let _ = self.events_tx.send(event.clone());
        event
    }

    /// Commit the race event exactly once, at WHICHEVER leg runs first:
    /// under subscribe-first handling the commit lands after the
    /// receiver exists (buffered live AND in the durable log the
    /// catch-up reads — an overlap one dedup must absorb); under the old
    /// read-first handling it lands after `events` produced its
    /// snapshot and before any receiver exists — in NEITHER, the
    /// permanent gap the finding describes.
    fn fire_race_once(&self) {
        let mut state = self.state.lock().expect("race log lock poisoned");
        if state.race_committed {
            return;
        }
        state.race_committed = true;
        drop(state);
        self.commit(SessionEventData::TurnStart { turn: TurnId(2) });
    }
}

impl SessionLog for RaceLog {
    fn id(&self) -> SessionId {
        self.session.clone()
    }

    fn append(
        &self,
        batch: Vec<SessionEventData>,
        _now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        Ok(batch.into_iter().map(|data| self.commit(data)).collect())
    }

    fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent> {
        let state = self.state.lock().expect("race log lock poisoned");
        let snapshot: Vec<SessionEvent> = state
            .events
            .iter()
            .filter(|event| from.is_none_or(|from| event.seq >= from))
            .cloned()
            .collect();
        drop(state);
        // The commit happens AFTER the snapshot: whatever this call
        // returned can never contain the race event.
        self.fire_race_once();
        snapshot
    }

    fn projection(&self) -> Projection {
        Projection::default()
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SessionEvent> {
        // The receiver exists BEFORE the race commit: under
        // subscribe-first handling the overlap sits in this buffer too.
        let receiver = self.events_tx.subscribe();
        self.fire_race_once();
        receiver
    }

    fn subscribe_transient(&self) -> tokio::sync::broadcast::Receiver<AssistantDelta> {
        self.deltas_tx.subscribe()
    }

    fn publish_transient(&self, _delta: AssistantDelta) {}

    fn is_settled(&self, _operation: &OperationId) -> bool {
        false
    }
}

/// A store exposing exactly one openable session over its [`RaceLog`].
struct RaceStore {
    log: Arc<RaceLog>,
}

impl SessionStore for RaceStore {
    fn create(
        &self,
        _parent: Option<SessionId>,
        _now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        Err(SessionError::Persistence {
            detail: "the race store mints no sessions".to_owned(),
        })
    }

    fn create_with_id(
        &self,
        _id: SessionId,
        _parent: Option<SessionId>,
        _now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        Err(SessionError::Persistence {
            detail: "the race store mints no sessions".to_owned(),
        })
    }

    fn open(&self, id: &SessionId) -> Result<SessionHandle, SessionError> {
        if id == &self.log.id() {
            // Two steps: `Arc::clone` keeps the concrete type, then the
            // annotated binding performs the unsized coercion — calling
            // `SessionHandle::new` directly would pin `Arc::clone`'s `T`
            // to `dyn SessionLog` and refuse the `&Arc<RaceLog>`.
            let concrete: Arc<RaceLog> = Arc::clone(&self.log);
            let log: Arc<dyn SessionLog> = concrete;
            Ok(SessionHandle::new(log))
        } else {
            Err(SessionError::UnknownSession)
        }
    }
}

/// Round 3 (c): the session-events route used to read the log BEFORE
/// subscribing, so an event committed between the two calls landed in
/// neither the catch-up nor the live feed — a permanent gap. With the
/// scripted log, event 2 commits exactly inside that window: the
/// stream must deliver 1, 2, 3 — each exactly once, the overlap
/// redelivered by neither leg (the live leg skips seqs the catch-up
/// already carried), and the live tail still following.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_delivers_the_subscribe_read_overlap_exactly_once() {
    let log = RaceLog::new();
    let store = Arc::new(RaceStore {
        log: Arc::clone(&log),
    });
    let state = Arc::new(GatewayState::new(
        store,
        Arc::new(ErrRegistry),
        Arc::new(SettlingDriver),
        None,
    ));
    let app = router(Arc::clone(&state)).inner;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = serve(listener, app).await;
    });

    // Event 3 commits live once the stream is open: the live tail must
    // carry it after the catch-up prefix.
    let late_log = Arc::clone(&log);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        late_log.commit(SessionEventData::TurnStart { turn: TurnId(3) });
    });

    let session = log.id();
    let mut stream = reqwest::Client::new()
        .get(format!("http://{addr}/v1/sessions/{}/events", session.0))
        .send()
        .await
        .expect("opens the SSE stream")
        .bytes_stream();

    let mut ids: Vec<u64> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while ids.len() < 3 && std::time::Instant::now() < deadline {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(500), stream.next()).await
        {
            let text = String::from_utf8_lossy(&chunk.expect("chunk")).into_owned();
            for frame in text.split("\n\n") {
                for line in frame.lines() {
                    if let Some(value) = line.strip_prefix("id:") {
                        let seq = value.trim().parse::<u64>().expect("seq id");
                        ids.push(seq);
                    }
                }
            }
        }
    }
    assert_eq!(
        ids,
        vec![1, 2, 3],
        "the subscribe/read overlap (seq 2) arrives exactly once and the live tail follows"
    );
}

// ---------------------------------------------------------------------------
// FE-A5: the ask's disclosure fields reach the frontend
// ---------------------------------------------------------------------------

/// RED (pd6): the notice carried only summary/expiry/digest — the asker's
/// `scope` and `risk` disclosure had no path to the deciding human. The
/// pending snapshot (the JSON `/v1/approvals/pending` emits, the same
/// struct the SSE feed serializes) now carries both, with the risk tier
/// on the lowercase wire vocabulary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pending_notice_carries_scope_and_risk() {
    use prax_contract::approval::Risk;

    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let state = Arc::new(GatewayState::new(
        sessions,
        Arc::new(ErrRegistry),
        Arc::new(SettlingDriver),
        None,
    ));
    let decider = state.decider_bridge();
    let ask = ApprovalAsk {
        session: SessionId(uuid::Uuid::new_v4()),
        operation_hash: "fedcba9876543210".to_owned(),
        summary: "policy: `rm -rf ./build`".to_owned(),
        expires_at: prax_contract::session::now_millis().0 + 60_000,
        scope: "rm".to_owned(),
        risk: Risk::High,
    };

    let bridge = std::thread::spawn(move || decider.decide(&ask));

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let notice = loop {
        let mut pending = state.pending_approvals();
        if let Some(notice) = pending.pop() {
            break notice;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the ask never surfaced as pending: {:?}",
            state.pending_approvals()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(notice.scope, "rm", "the scope reaches the frontend");
    assert_eq!(
        notice.risk,
        Risk::High,
        "the risk tier reaches the frontend"
    );

    // The wire shape: the pending JSON includes both fields, and the
    // risk reads lowercase (what a frontend matches on).
    let json = serde_json::to_value(state.pending_approvals()).expect("the snapshot serializes");
    let first = json
        .as_array()
        .and_then(|items| items.first())
        .expect("one pending");
    assert_eq!(first.get("scope").and_then(|v| v.as_str()), Some("rm"));
    assert_eq!(first.get("risk").and_then(|v| v.as_str()), Some("high"));

    // Unblock the bridge thread (an allow lands; the test asserts only
    // the join).
    assert!(
        state.respond(
            &notice.approval,
            prax_frontend_gateway::state::ApprovalAnswer::Allow
        ),
        "the pending bridge answers"
    );
    bridge.join().expect("the bridge thread joins");
}
