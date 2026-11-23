//! The `task` tool: delegation through the manager, correlation exact.

use std::sync::Arc;

use prax_contract::orchestration::SubagentStop;
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_orchestration::manager::{Budget, ChildOutcome, SubagentManagerService};
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

struct ScriptedChild {
    output: &'static str,
}

impl ChildExecutor for ScriptedChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: self.output.to_owned(),
        }
    }
}

fn rig(
    output: &'static str,
) -> (
    prax_orchestration::task_tool::TaskTool,
    Arc<SessionCore>,
    SessionId,
) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let tool = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(ScriptedChild { output }),
        0,
        Budget::default(),
    );
    (tool, sessions, session)
}

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under the given agent and a fresh token.
fn ctx_for(session: &SessionId, agent: &AgentId) -> ToolContext {
    ToolContext {
        session: SessionId(session.0),
        agent: AgentId(agent.0),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

#[test]
fn task_returns_the_child_output_and_ledgers_lineage() {
    let (tool, sessions, session) = rig("the analysis is done");
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "analyze the dataset" }),
        )
        .expect("tool settles");
    let ToolOutcome::Succeeded { content, .. } = &outcome else {
        panic!("expected success, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("the analysis is done"),
        "child output flows back"
    );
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
        "ledger: {tags:?}"
    );
}

#[test]
fn task_at_max_depth_fails_honestly() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let tool = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(ScriptedChild { output: "never" }),
        prax_orchestration::manager::max_depth(),
        Budget::default(),
    );
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "go deeper" }),
        )
        .expect("tool settles with a failure");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "depth ceiling is an honest failure"
    );
}

/// The durable delegation event must attribute to the REAL parent agent
/// from the call context: a fresh random id per call orphaned the
/// lineage (and silently defeated the manager's per-parent concurrency
/// cap, since no two calls ever shared a parent).
#[test]
fn task_delegation_ledger_records_the_real_parent_agent() {
    let (tool, sessions, session) = rig("child work");
    let parent = AgentId(uuid::Uuid::new_v4());
    let ctx = ctx_for(&session, &parent);
    for prompt in ["first delegation", "second delegation"] {
        let outcome = tool
            .invoke_with_session(&ctx, &serde_json::json!({ "prompt": prompt }))
            .expect("tool settles");
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "delegation runs: {outcome:?}"
        );
    }
    let events = sessions.open(&session).expect("opens").events(None);
    let parents: Vec<AgentId> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Activated { parent, .. }) => {
                Some(AgentId(parent.0))
            }
            _ => None,
        })
        .collect();
    assert_eq!(parents.len(), 2, "two delegations, two activations");
    assert!(
        parents.iter().all(|recorded| recorded == &parent),
        "every ledger event records the REAL parent {parent:?}, got {parents:?}"
    );
}
