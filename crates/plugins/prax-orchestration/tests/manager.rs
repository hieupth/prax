//! Manager behavior: budgets, lineage ledger, exactly-one settlement.

use std::sync::Arc;

use prax_contract::orchestration::SubagentStop;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{SessionEventData, SubagentEvent};
use prax_orchestration::manager::{
    ActivationRequest, Budget, ChildOutcome, SubagentError, SubagentManagerService, max_depth,
};
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

struct InstantChild {
    output: &'static str,
}

impl ChildExecutor for InstantChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: self.output.to_owned(),
        }
    }
}

struct NeverRuns;

impl ChildExecutor for NeverRuns {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        unreachable!(
            "the manager must refuse before running: {:?}",
            job.activation
        )
    }
}

fn rig() -> (Arc<SessionCore>, SubagentManagerService, SessionId) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = SubagentManagerService::new(Arc::clone(&sessions));
    (sessions, manager, session)
}

fn request(parent_session: &SessionId, depth: u32, budget: Budget) -> ActivationRequest {
    ActivationRequest {
        parent: AgentId(uuid::Uuid::new_v4()),
        parent_session: SessionId(parent_session.0),
        task: "analyze the data".to_owned(),
        depth,
        budget,
    }
}

#[test]
fn activation_ledgers_before_and_after_the_child_runs() {
    let (sessions, manager, session) = rig();
    let outcome = manager
        .start(
            &request(&session, 0, Budget::default()),
            &InstantChild { output: "done" },
        )
        .expect("activation completes");

    assert_eq!(outcome.stop, SubagentStop::Completed);
    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags,
        vec![
            "subagent/activated".to_owned(),
            "subagent/settled".to_owned()
        ],
        "the lineage ledger reads activated → settled: {tags:?}"
    );
    // The settled event names the same activation.
    assert!(matches!(
        &events[1].data,
        SessionEventData::Subagent(SubagentEvent::Settled { activation, .. })
            if activation.0 == outcome.activation.0
    ));
}

#[test]
fn depth_ceiling_refuses_before_anything_runs() {
    let (_sessions, manager, session) = rig();
    let error = manager
        .start(
            &request(&session, max_depth(), Budget::default()),
            &NeverRuns,
        )
        .expect_err("runaway delegation must refuse");
    assert!(
        matches!(error, SubagentError::DepthCeiling { depth } if depth == max_depth()),
        "got {error:?}"
    );
}

#[test]
fn concurrency_cap_counts_live_children() {
    let (_sessions, manager, session) = rig();
    let budget = Budget {
        max_steps: 4,
        max_concurrent: 1,
    };
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut first = request(&session, 0, budget);
    first.parent = AgentId(parent.0);
    let mut second = request(&session, 0, budget);
    second.parent = AgentId(parent.0);

    // First completes (settled), so the cap counts only LIVE children.
    manager
        .start(&first, &InstantChild { output: "one" })
        .expect("first completes");
    manager
        .start(&second, &InstantChild { output: "two" })
        .expect("second runs: the first already settled");
    assert_eq!(manager.live_count(&parent), 0, "both settled");
}

#[test]
fn settle_is_exactly_once() {
    let (_sessions, manager, session) = rig();
    let outcome = manager
        .start(
            &request(&session, 0, Budget::default()),
            &InstantChild { output: "x" },
        )
        .expect("completes");
    assert!(manager.is_settled(&outcome.activation));
    let again = manager.settle(outcome, now_millis());
    assert_eq!(again, Err(SubagentError::UnknownActivation));
    let stranger = manager.settle(
        ChildOutcome {
            activation: prax_contract::orchestration::ActivationId(uuid::Uuid::new_v4()),
            stop: SubagentStop::Completed,
            output: String::new(),
        },
        now_millis(),
    );
    assert_eq!(stranger, Err(SubagentError::UnknownActivation));
}
