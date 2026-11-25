//! In-process executor: the activation's cancellation token is observed
//! at entry — a flipped token aborts before any child turn starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::orchestration::{
    ActivationId, ChildTurnLimits, ChildTurnReport, ChildTurnRunner, SubagentStop,
};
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
        _limits: ChildTurnLimits,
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
            task: "probe".to_owned(),
            depth: 0,
            budget: Budget::default(),
            allowed_tools: None,
            route: None,
        },
        activation: ActivationId(uuid::Uuid::new_v4()),
        child: AgentId(uuid::Uuid::new_v4()),
        child_session: SessionId(uuid::Uuid::new_v4()),
        cancellation,
    }
}

/// The shipped adapter threads the token: a flipped token interrupts the
/// activation BEFORE the child turn starts — no doomed turn is driven.
#[test]
fn flipped_token_interrupts_before_the_child_turn_starts() {
    let (_sessions, parent, turns, executor) = rig();
    let token = CancellationToken::new();
    token.cancel();

    let outcome = executor.run(job(parent, token));

    assert_eq!(outcome.stop, SubagentStop::Interrupted);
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
        _limits: ChildTurnLimits,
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

/// A runner that reports the lossy shape a REAL truncation produces —
/// `Ok` with an empty text and the step-limit flag DOWN — while the
/// durable child log tells the truth about how the turn ended. The
/// executor must settle the honest terminal from that ledger, never
/// `Completed` over silence.
struct TruncatingRunner {
    sessions: Arc<dyn SessionStore>,
    reason: TurnEndReason,
}

impl ChildTurnRunner for TruncatingRunner {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        session: &SessionId,
        _task: &str,
        _limits: ChildTurnLimits,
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
                        reason: self.reason.clone(),
                    },
                ],
                now_millis(),
            )
            .map_err(|error| error.to_string())?;
        Ok(ChildTurnReport {
            final_text: String::new(),
            hit_step_limit: false,
        })
    }
}

fn truncating_rig(reason: TurnEndReason) -> (InProcessExecutor, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let parent = sessions.create(None, now_millis()).expect("session").id();
    let executor = InProcessExecutor::new(
        Arc::clone(&sessions),
        Arc::new(TruncatingRunner {
            sessions: Arc::clone(&sessions),
            reason,
        }),
    );
    (executor, parent)
}

/// A child turn the budget cut off (empty text, step-limit flag down)
/// must settle the LIMIT terminal with the true reason — not
/// `Completed` with silence, which the parent would read as success.
#[test]
fn a_budget_truncated_child_turn_is_not_completed() {
    let (executor, parent) = truncating_rig(TurnEndReason::MaxTokens);

    let outcome = executor.run(job(parent, CancellationToken::new()));

    assert_eq!(
        outcome.stop,
        SubagentStop::MaxTokens,
        "a budget-cut turn settles the limit terminal, not Completed"
    );
    assert!(
        !outcome.output.is_empty(),
        "the limit terminal carries why, never silence: {:?}",
        outcome.output
    );
}

/// A child turn that died on a provider failure (the driver ledgers a
/// `TurnEndReason::Error`, then reports `Ok` with empty text and the
/// limit flag down) settles `Error` with the true reason carried.
#[test]
fn a_failed_child_turn_carries_the_true_reason() {
    let (executor, parent) = truncating_rig(TurnEndReason::Error {
        failure: prax_contract::llm::LlmFailure {
            message: prax_contract::error::SafeString("turn ended on MaxTokens".to_owned()),
            code: prax_contract::error::ProviderFailureCode("finish".to_owned()),
            kind: prax_contract::llm::FailureKind::Other,
            status: None,
            provider_request_id: None,
            retry_after: None,
        },
    });

    let outcome = executor.run(job(parent, CancellationToken::new()));

    assert_eq!(outcome.stop, SubagentStop::Error);
    assert!(
        outcome.output.contains("turn ended on MaxTokens"),
        "the true reason survives into the outcome: {:?}",
        outcome.output
    );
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
                task: "lineage".to_owned(),
                depth: 0,
                budget: Budget::default(),
                allowed_tools: None,
                route: None,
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

/// A runner that captures the limits the executor hands the seam — the
/// witness that the delegation budget actually travels.
struct LimitsCapturingRunner {
    seen: Arc<std::sync::Mutex<Option<ChildTurnLimits>>>,
}

impl ChildTurnRunner for LimitsCapturingRunner {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        _session: &SessionId,
        _task: &str,
        limits: ChildTurnLimits,
    ) -> Result<ChildTurnReport, String> {
        *self.seen.lock().expect("capture lock poisoned") = Some(limits);
        Ok(ChildTurnReport {
            final_text: "done".to_owned(),
            hit_step_limit: false,
        })
    }
}

/// The delegation budget reaches the runner seam: the executor maps the
/// job's `budget.max_steps` onto the child-turn limits, so the driver
/// can enforce the delegator's grant inside the child turn.
#[test]
fn the_delegation_budget_travels_to_the_runner_seam() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let parent = sessions.create(None, now_millis()).expect("session").id();
    let seen = Arc::new(std::sync::Mutex::new(None));
    let executor = InProcessExecutor::new(
        Arc::clone(&sessions),
        Arc::new(LimitsCapturingRunner {
            seen: Arc::clone(&seen),
        }),
    );

    let mut request_job = job(parent, CancellationToken::new());
    request_job.request.budget.max_steps = 7;
    executor.run(request_job);

    let captured = seen.lock().expect("capture lock poisoned");
    assert_eq!(
        *captured,
        Some(ChildTurnLimits {
            max_steps: 7,
            route: None,
            allowed_tools: None,
        }),
        "the job's budget.max_steps reaches the seam, not a default"
    );
}

/// Emits progress notes mid-child-turn and proves they land in the
/// parent ledger WHILE it runs — the mid-delegation proof, from inside
/// the child turn itself.
struct NotingRunner {
    sessions: Arc<dyn SessionStore>,
    parent: SessionId,
}

fn parent_notes(sessions: &Arc<dyn SessionStore>, parent: &SessionId) -> Vec<String> {
    sessions
        .open(parent)
        .expect("parent opens")
        .events(None)
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::SystemMessage { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

impl ChildTurnRunner for NotingRunner {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        _session: &SessionId,
        _task: &str,
        _limits: ChildTurnLimits,
    ) -> Result<ChildTurnReport, String> {
        Ok(ChildTurnReport {
            final_text: "done".to_owned(),
            hit_step_limit: false,
        })
    }

    fn run_child_turn_with_progress(
        &self,
        _agent: AgentId,
        _session: &SessionId,
        _task: &str,
        _limits: ChildTurnLimits,
        progress: &mut (dyn FnMut(String) + Send),
    ) -> Result<ChildTurnReport, String> {
        progress("con: drafting the plan".to_owned());
        let seen = parent_notes(&self.sessions, &self.parent);
        // The mid-delegation proof rides the seam's own Result: a note
        // missing from the parent ledger WHILE the child runs fails the
        // child turn, and the outer test sees the settled consequence.
        if !seen.iter().any(|note| note == "con: drafting the plan") {
            return Err(format!(
                "the note must be in the parent ledger mid-delegation: {seen:?}"
            ));
        }
        progress("con tool: builtin/run".to_owned());
        Ok(ChildTurnReport {
            final_text: "done".to_owned(),
            hit_step_limit: false,
        })
    }
}

/// A delegation surfaces its child's progress in the PARENT ledger
/// before the delegation settles: compact `SystemMessage` notes written
/// while the child turn runs, so the parent's log is not silent for the
/// whole delegation. Red on old code: the executor drove the child
/// through the plain seam and the parent ledger stayed quiet until the
/// child's terminal.
#[test]
fn delegation_notes_reach_the_parent_ledger_before_the_child_settles() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let parent = sessions.create(None, now_millis()).expect("session").id();
    let executor = InProcessExecutor::new(
        Arc::clone(&sessions),
        Arc::new(NotingRunner {
            sessions: Arc::clone(&sessions),
            parent: parent.clone(),
        }),
    );

    let outcome = executor.run(job(parent.clone(), CancellationToken::new()));
    assert!(
        matches!(outcome.stop, SubagentStop::Completed),
        "the delegation still settles honestly: {outcome:?}"
    );
    assert_eq!(
        outcome.output, "done",
        "the child's final text is unchanged"
    );

    let notes = parent_notes(&sessions, &parent);
    assert!(
        notes.contains(&"con tool: builtin/run".to_owned()),
        "the tool note landed too: {notes:?}"
    );
    assert!(notes.len() >= 2, "every emitted note landed: {notes:?}");
}
