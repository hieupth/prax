//! In-process executor: the activation's cancellation token is observed
//! at entry — a flipped token aborts before any child turn starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::orchestration::{ActivationId, ChildTurnReport, ChildTurnRunner, SubagentStop};
use prax_contract::session::{
    AgentId, SessionEventData, SessionId, SessionStore, SubagentEvent, TurnEndReason, TurnId,
};
use prax_contract::tool::CancellationToken;
use prax_orchestration::in_process::InProcessExecutor;
use prax_orchestration::manager::{
    ActivationJob, ActivationRequest, Budget, SubagentManagerService,
};
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

/// Counts the child turns actually driven — an interrupted activation
/// must drive zero.
struct TurnCounter(Arc<AtomicUsize>);

impl ChildTurnRunner for TurnCounter {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        _session: &SessionId,
        _task: &str,
    ) -> Result<ChildTurnReport, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ChildTurnReport {
            final_text: "done".to_owned(),
            hit_step_limit: false,
        })
    }
}

fn rig() -> (
    Arc<dyn SessionStore>,
    SessionId,
    Arc<AtomicUsize>,
    InProcessExecutor,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let parent = sessions.create(None, now_millis()).expect("session").id();
    let turns = Arc::new(AtomicUsize::new(0));
    let executor = InProcessExecutor::new(
        Arc::clone(&sessions),
        Arc::new(TurnCounter(Arc::clone(&turns))),
    );
    (sessions, parent, turns, executor)
}

fn job(parent_session: SessionId, cancellation: CancellationToken) -> ActivationJob {
    ActivationJob {
        request: ActivationRequest {
            parent: AgentId(uuid::Uuid::new_v4()),
            parent_session,
            task: "child work".to_owned(),
            depth: 0,
            budget: Budget::default(),
        },
        activation: ActivationId(uuid::Uuid::new_v4()),
        child: AgentId(uuid::Uuid::new_v4()),
        child_session: SessionId(uuid::Uuid::new_v4()),
        cancellation,
    }
}

/// The shipped adapter threads the token: a flipped token aborts the
/// activation BEFORE the child turn starts — no doomed turn is driven.
#[test]
fn flipped_token_aborts_before_the_child_turn_starts() {
    let (_sessions, parent, turns, executor) = rig();
    let token = CancellationToken::new();
    token.cancel();

    let outcome = executor.run(job(parent, token));

    assert_eq!(outcome.stop, SubagentStop::Aborted);
    assert_eq!(
        turns.load(Ordering::SeqCst),
        0,
        "no doomed child turn is driven"
    );
}

/// A fresh token runs the child turn to its natural completion.
#[test]
fn fresh_token_runs_the_child_turn() {
    let (_sessions, parent, turns, executor) = rig();

    let outcome = executor.run(job(parent, CancellationToken::new()));

    assert_eq!(outcome.stop, SubagentStop::Completed);
    assert_eq!(outcome.output, "done");
    assert_eq!(turns.load(Ordering::SeqCst), 1);
}

/// A runner that leaves the durable trace a real child turn does:
/// `TurnStart` + `TurnEnd` committed on the session it was handed.
struct TurnWritingRunner {
    sessions: Arc<dyn SessionStore>,
}

impl ChildTurnRunner for TurnWritingRunner {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        session: &SessionId,
        _task: &str,
    ) -> Result<ChildTurnReport, String> {
        let handle = self
            .sessions
            .open(session)
            .map_err(|error| error.to_string())?;
        handle
            .append(
                vec![
                    SessionEventData::TurnStart { turn: TurnId(0) },
                    SessionEventData::TurnEnd {
                        turn: TurnId(0),
                        reason: TurnEndReason::Completed,
                    },
                ],
                now_millis(),
            )
            .map_err(|error| error.to_string())?;
        Ok(ChildTurnReport {
            final_text: "child done".to_owned(),
            hit_step_limit: false,
        })
    }
}

/// The lineage the manager ledgered names the REAL child log: the
/// session id recorded in the parent's subagent/activated event opens,
/// points back at the parent, and holds the child turn events. (The
/// executor once minted its own id instead — the ledger then named a
/// session that never existed, unreachable by any durable id, so crash
/// recovery could not reconnect the child log to its activation.)
#[test]
fn ledgered_child_session_is_the_real_child_session() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let parent_session = sessions.create(None, now_millis()).expect("session").id();
    // The services take the seam; the concrete core stays in hand for
    // the header read below.
    let store = Arc::clone(&sessions);
    let store: Arc<dyn SessionStore> = store;
    let manager = SubagentManagerService::new(Arc::clone(&store));
    let executor: Arc<dyn ChildExecutor> = Arc::new(InProcessExecutor::new(
        Arc::clone(&store),
        Arc::new(TurnWritingRunner {
            sessions: Arc::clone(&store),
        }),
    ));

    manager
        .start(
            &ActivationRequest {
                parent: AgentId(uuid::Uuid::new_v4()),
                parent_session: SessionId(parent_session.0),
                task: "child work".to_owned(),
                depth: 1,
                budget: Budget::default(),
            },
            executor.as_ref(),
        )
        .expect("activation completes");

    // The lineage record the PARENT's log carries...
    let child_session = sessions
        .open(&parent_session)
        .expect("opens")
        .events(None)
        .iter()
        .find_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Activated { child, .. }) => {
                let (_, session) = child;
                Some(SessionId(session.0))
            }
            _ => None,
        })
        .expect("the activation is ledgered before the child runs");

    // ...opens, points back at the parent, and holds the child turn —
    // the ledgered id IS the child log.
    let child = sessions
        .open(&child_session)
        .expect("the ledgered child session opens");
    assert_eq!(child.id(), child_session);
    assert_eq!(child.header().parent_session, Some(parent_session));
    let tags: Vec<String> = child
        .events(None)
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags,
        vec![
            prax_contract::session::tags::TURN_START.to_owned(),
            prax_contract::session::tags::TURN_END.to_owned(),
        ],
        "the child turn ran on the ledgered log: {tags:?}"
    );
}
