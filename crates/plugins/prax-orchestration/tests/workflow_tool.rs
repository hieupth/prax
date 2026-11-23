//! The `workflow` tool: valid DAG → terminal; broken spec → honest fail.

use std::sync::Arc;

use prax_contract::orchestration::{SubagentStop, WorkflowStop};
use prax_contract::session::{AgentId, SessionEventData, SessionId, WorkflowEvent};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_orchestration::engine::{EngineConfig, WorkflowEngine};
use prax_orchestration::manager::{ChildOutcome, SubagentManagerService};
use prax_orchestration::run::WorkflowService;
use prax_orchestration::subagents::ChildExecutor;
use prax_orchestration::workflow_tool::WorkflowTool;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

struct OkChild;

impl ChildExecutor for OkChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "node ok".to_owned(),
        }
    }
}

/// One rig = one shared session store: the tool's engine and the
/// invoked session must be the same store.
fn tool_with_session() -> (WorkflowTool, Arc<SessionCore>, SessionId) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(runs, manager, Arc::new(OkChild), EngineConfig { width: 2 });
    (WorkflowTool::new(Arc::new(engine)), sessions, session)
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
fn valid_dag_returns_the_completed_terminal() {
    let (tool, _sessions, session) = tool_with_session();
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({
                "spec": { "nodes": [
                    { "id": "a", "task": "first" },
                    { "id": "b", "task": "second", "depends_on": ["a"] },
                ]}
            }),
        )
        .expect("settles");
    let ToolOutcome::Succeeded { content, .. } = &outcome else {
        panic!("expected success, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("completed"),
        "terminal text: {content:?}"
    );
    let _ = WorkflowStop::Completed;
}

#[test]
fn broken_spec_fails_without_running_anything() {
    let (tool, _sessions, session) = tool_with_session();
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({
                "spec": { "nodes": [
                    { "id": "a", "task": "x", "depends_on": ["b"] },
                    { "id": "b", "task": "y", "depends_on": ["a"] },
                ]}
            }),
        )
        .expect("settles with a failure");
    let ToolOutcome::Failed { content, .. } = &outcome else {
        panic!("a cyclic spec must fail honestly, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("invalid workflow spec"),
        "reason surfaces: {content:?}"
    );
}

/// The run's durable lineage must attribute to the REAL parent agent
/// from the call context — same defect class as the `task` tool's
/// fabricated parent id.
#[test]
fn workflow_run_records_the_real_parent_agent() {
    let (tool, sessions, session) = tool_with_session();
    let parent = AgentId(uuid::Uuid::new_v4());
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "spec": { "nodes": [{ "id": "a", "task": "first" }] }
            }),
        )
        .expect("settles");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "single-node run completes: {outcome:?}"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    let started = events.iter().find_map(|event| match &event.data {
        SessionEventData::Workflow(WorkflowEvent::Started { parent, .. }) => {
            Some(AgentId(parent.0))
        }
        _ => None,
    });
    assert_eq!(
        started,
        Some(parent),
        "the run's Started event carries the real parent, got {started:?}"
    );
}
