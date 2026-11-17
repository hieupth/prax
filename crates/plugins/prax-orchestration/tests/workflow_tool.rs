//! The `workflow` tool: valid DAG → terminal; broken spec → honest fail.

use std::sync::Arc;

use prax_contract::orchestration::{SubagentStop, WorkflowStop};
use prax_contract::tool::ToolOutcome;
use prax_orchestration::engine::{EngineConfig, WorkflowEngine};
use prax_orchestration::manager::{ChildOutcome, SubagentManagerService};
use prax_orchestration::run::WorkflowService;
use prax_orchestration::subagents::ChildExecutor;
use prax_orchestration::workflow_tool::WorkflowTool;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_tools::registry::ToolImpl;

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
fn tool_with_session() -> (WorkflowTool, prax_contract::session::SessionId) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(runs, manager, Arc::new(OkChild), EngineConfig { width: 2 });
    (WorkflowTool::new(Arc::new(engine)), session)
}

#[test]
fn valid_dag_returns_the_completed_terminal() {
    let (tool, session) = tool_with_session();
    let outcome = tool
        .invoke_with_session(
            &session,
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
    let (tool, session) = tool_with_session();
    let outcome = tool
        .invoke_with_session(
            &session,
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
