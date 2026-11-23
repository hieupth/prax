//! In-process executor: the activation's cancellation token is observed
//! at entry — a flipped token aborts before any child turn starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::orchestration::{ActivationId, ChildTurnReport, ChildTurnRunner, SubagentStop};
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::CancellationToken;
use prax_orchestration::in_process::InProcessExecutor;
use prax_orchestration::manager::{ActivationJob, ActivationRequest, Budget};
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
    Arc<SessionCore>,
    SessionId,
    Arc<AtomicUsize>,
    InProcessExecutor,
) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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
