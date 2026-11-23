//! The `workflow` tool: valid DAG → terminal; broken spec → honest fail.

use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::orchestration::{SubagentStop, WorkflowStop};
use prax_contract::session::{
    AgentId, SessionEventData, SessionId, SessionStore, WorkflowEvent, WorkflowNodeOutcome,
};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_orchestration::dag::WorkflowSpec;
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
/// invoked session must be the same store. The run registry comes back
/// too, so tests can craft interrupted runs for the resume surface.
fn tool_with_session() -> (
    WorkflowTool,
    Arc<dyn SessionStore>,
    SessionId,
    Arc<WorkflowService>,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(
        Arc::clone(&runs),
        manager,
        Arc::new(OkChild),
        EngineConfig { width: 2 },
    );
    (WorkflowTool::new(Arc::new(engine)), sessions, session, runs)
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
    let (tool, _sessions, session, _runs) = tool_with_session();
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
    let (tool, _sessions, session, _runs) = tool_with_session();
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
    let (tool, sessions, session, _runs) = tool_with_session();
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

/// The production resume surface: the tool's `resume` argument drives
/// the engine's resume end to end. An interrupted run (settled `a`,
/// crashed before its terminal) is CONTINUED — one `workflow/started`
/// total, `a` never re-executes, `b` runs, exactly one terminal lands.
#[test]
fn workflow_tool_resume_argument_drives_resume_end_to_end() {
    let (tool, sessions, session, runs) = tool_with_session();
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec_json = serde_json::json!({
        "nodes": [
            { "id": "a", "task": "first" },
            { "id": "b", "task": "second", "depends_on": ["a"] },
        ]
    });
    // The interruption: a run that settled `a` and died before any
    // terminal — what a crash between node settlements leaves behind.
    let spec = WorkflowSpec::from_value(&spec_json).expect("valid spec");
    let handle = runs.open(&parent, &session, &spec).expect("opens");
    runs.settle_node(
        &handle,
        "a",
        WorkflowNodeOutcome::Completed,
        None,
        now_millis(),
    )
    .expect("a settles");
    let run_id = handle.run.0.to_string();

    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "resume": run_id,
                "spec": spec_json,
            }),
        )
        .expect("settles");
    let ToolOutcome::Succeeded { content, .. } = &outcome else {
        panic!("the resumed run completes, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("completed"),
        "terminal text: {content:?}"
    );

    let events = sessions.open(&session).expect("opens").events(None);
    let mut started_runs: Vec<uuid::Uuid> = Vec::new();
    let mut a_settled = 0;
    let mut b_settled = 0;
    let mut terminals = Vec::new();
    for event in &events {
        match &event.data {
            SessionEventData::Workflow(WorkflowEvent::Started { run, .. }) => {
                started_runs.push(run.0);
            }
            SessionEventData::Workflow(WorkflowEvent::NodeSettled { node, .. }) => {
                match node.0.as_str() {
                    "a" => a_settled += 1,
                    "b" => b_settled += 1,
                    _ => {}
                }
            }
            SessionEventData::Workflow(WorkflowEvent::Settled { stop, .. }) => {
                terminals.push(*stop);
            }
            _ => {}
        }
    }
    assert_eq!(
        started_runs,
        vec![handle.run.0],
        "no fresh run starts; the interrupted run id continues: {started_runs:?}"
    );
    assert_eq!(
        (a_settled, b_settled),
        (1, 1),
        "`a` is reused, not re-run; `b` executes once"
    );
    assert_eq!(
        terminals,
        vec![WorkflowStop::Completed],
        "exactly one terminal lands: {terminals:?}"
    );
}

/// The schema is honest: `resume` needs a workflow run id — a garbled
/// one is refused at the tool boundary, never silently run as a fresh
/// workflow.
#[test]
fn resume_with_a_garbled_run_id_is_refused_not_run_fresh() {
    let (tool, _sessions, session, _runs) = tool_with_session();
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({
                "resume": "not-a-run-id",
                "spec": { "nodes": [{ "id": "a", "task": "first" }] },
            }),
        )
        .expect("settles with a refusal");
    let ToolOutcome::Failed { content, .. } = &outcome else {
        panic!("a garbled run id must refuse, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("resume"),
        "the refusal names the `resume` argument: {content:?}"
    );
}

/// Resume refusals — digest conflict, unknown run, already-settled —
/// are CONFLICTS with the run's committed ledger state, not an
/// unavailable engine. `Unavailable` lied: the engine and its store
/// were healthy the whole time; the caller's request contradicted what
/// the ledger had committed, and retrying it can never succeed.
#[test]
fn resume_refusal_is_conflict_not_unavailable() {
    let (tool, _sessions, session, runs) = tool_with_session();
    let parent = AgentId(uuid::Uuid::new_v4());
    let original = serde_json::json!({
        "nodes": [{ "id": "a", "task": "first" }]
    });
    let spec = WorkflowSpec::from_value(&original).expect("valid spec");

    // (1) Digest conflict: the run started with a DIFFERENT spec.
    let handle = runs.open(&parent, &session, &spec).expect("opens");
    let changed = serde_json::json!({
        "nodes": [{ "id": "a", "task": "a DIFFERENT task" }]
    });
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "resume": handle.run.0.to_string(),
                "spec": changed,
            }),
        )
        .expect("settles with a refusal");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Conflict { .. },
                ..
            }
        ),
        "a digest conflict is a Conflict, got {outcome:?}"
    );

    // (2) Unknown run: no `workflow/started` ever landed for this id.
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "resume": uuid::Uuid::new_v4().to_string(),
                "spec": original,
            }),
        )
        .expect("settles with a refusal");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Conflict { .. },
                ..
            }
        ),
        "an unknown run id is a Conflict, got {outcome:?}"
    );

    // (3) Already-settled run: a recorded FINAL terminal plus unsettled
    // nodes refuses re-resume (the terminal is final, the DAG
    // unfinished). A `Failed` terminal is deliberately NOT final — a
    // failed run with unsettled nodes resumes — so the finality here
    // is pinned with `Cancelled`.
    let two_node = serde_json::json!({
        "nodes": [
            { "id": "a", "task": "first" },
            { "id": "b", "task": "second", "depends_on": ["a"] },
        ]
    });
    let settled_spec = WorkflowSpec::from_value(&two_node).expect("valid spec");
    let settled_handle = runs.open(&parent, &session, &settled_spec).expect("opens");
    runs.settle_run(
        &settled_handle,
        WorkflowStop::Cancelled,
        prax_contract::session::now_millis(),
    )
    .expect("terminal lands");
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "resume": settled_handle.run.0.to_string(),
                "spec": two_node,
            }),
        )
        .expect("settles with a refusal");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Conflict { .. },
                ..
            }
        ),
        "re-resuming a finally-settled run is a Conflict, got {outcome:?}"
    );
}

// ---------------------------------------------------------------------------
// Round 3 (fix3-orchestration): every result carries the run id, and
// per-node outcomes reach the model.
// ---------------------------------------------------------------------------

/// A child executor whose every node fails, for runs that settle
/// `Failed` through the tool.
struct FailingChild;

impl ChildExecutor for FailingChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Error,
            output: "node exploded".to_owned(),
        }
    }
}

/// Refuses exactly the run-terminal appends (`workflow/settled`), so a
/// run that finished its nodes still fails at the terminal — the
/// engine error path a crashed/dying ledger produces.
struct RefuseRunTerminal {
    inner: InMemorySink,
}

impl prax_sessions::core::EventSink for RefuseRunTerminal {
    fn append_lines(
        &self,
        session: SessionId,
        lines: &[String],
    ) -> Result<(), prax_sessions::core::SessionError> {
        if lines.iter().any(|line| line.contains("workflow/settled")) {
            return Err(prax_sessions::core::SessionError::Persistence {
                detail: "forced refusal of the run terminal".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(
        &self,
        session: SessionId,
    ) -> Result<Vec<String>, prax_sessions::core::SessionError> {
        self.inner.load_lines(session)
    }
}

fn tool_with(
    sink: Arc<dyn prax_sessions::core::EventSink>,
    executor: Arc<dyn ChildExecutor>,
) -> (WorkflowTool, Arc<dyn SessionStore>, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(runs, manager, executor, EngineConfig { width: 2 });
    (WorkflowTool::new(Arc::new(engine)), sessions, session)
}

fn value_of(outcome: &ToolOutcome) -> &serde_json::Value {
    let ToolOutcome::Succeeded { value, .. } = outcome else {
        panic!("expected a settled success, got {outcome:?}");
    };
    value
}

fn model_text_of(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content
            .iter()
            .map(|block| match block {
                prax_contract::llm::ContentBlock::Text { text } => text.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => format!("{other:?}"),
    }
}

/// The run id is the resume key, so EVERY tool result carries it: a
/// successful run names it in the structured value; a run that settled
/// `Failed` names it just the same. Without it the advertised
/// interrupted-run recovery is unreachable from the model — no output
/// ever surfaced the id a resume requires.
#[test]
fn every_settled_result_carries_the_run_id() {
    let spec = serde_json::json!({
        "spec": { "nodes": [{ "id": "a", "task": "first" }] }
    });

    let (tool, _sessions, session) = tool_with(Arc::new(InMemorySink::new()), Arc::new(OkChild));
    let outcome = tool
        .invoke_with_session(&ctx_for(&session, &AgentId(uuid::Uuid::new_v4())), &spec)
        .expect("settles");
    let value = value_of(&outcome);
    let run_id = value["run"]
        .as_str()
        .expect("the success result carries the run id");
    uuid::Uuid::parse_str(run_id).expect("the run id is a workflow run uuid");

    let (tool, _sessions, session) =
        tool_with(Arc::new(InMemorySink::new()), Arc::new(FailingChild));
    let outcome = tool
        .invoke_with_session(&ctx_for(&session, &AgentId(uuid::Uuid::new_v4())), &spec)
        .expect("settles");
    let value = value_of(&outcome);
    assert_eq!(
        value["stop"].as_str(),
        Some("Failed"),
        "the failing run settles the Failed terminal: {value}"
    );
    let failed_run_id = value["run"]
        .as_str()
        .expect("the failed result carries the run id too");
    uuid::Uuid::parse_str(failed_run_id).expect("a workflow run uuid");
    assert!(
        model_text_of(&outcome).contains(failed_run_id),
        "the model-visible text carries the run id as well"
    );
}

/// A run whose terminal append was refused (the crash/dying-ledger
/// shape) fails at the tool with the run id IN the failure — the model
/// can pass it to `resume` once the ledger is healthy again. An error
/// that hides the id leaves the crashed run unresumable forever.
#[test]
fn a_failed_run_result_names_the_run_id() {
    let (tool, _sessions, session) = tool_with(
        Arc::new(RefuseRunTerminal {
            inner: InMemorySink::new(),
        }),
        Arc::new(OkChild),
    );
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({
                "spec": { "nodes": [{ "id": "a", "task": "first" }] }
            }),
        )
        .expect("settles with a failure");
    let ToolOutcome::Failed { .. } = &outcome else {
        panic!("a refused terminal is a failed result, got {outcome:?}");
    };
    let text = model_text_of(&outcome);
    // The failure text carries a uuid-shaped run id the model could
    // resume with.
    let run_id = text
        .split_whitespace()
        .find(|word| uuid::Uuid::parse_str(word).is_ok())
        .unwrap_or_else(|| panic!("the failure names the run id a resume needs: {text}"));
    uuid::Uuid::parse_str(run_id).expect("parses");
}

/// A resume refusal (here: a digest conflict) carries the requested run
/// id back in the failure text — the caller passed it in, so the
/// refusal must name what it refused.
#[test]
fn a_resume_refusal_names_the_requested_run_id() {
    let (tool, _sessions, session, runs) = tool_with_session();
    let parent = AgentId(uuid::Uuid::new_v4());
    let original = serde_json::json!({
        "nodes": [{ "id": "a", "task": "first" }]
    });
    let spec = WorkflowSpec::from_value(&original).expect("valid spec");
    let handle = runs.open(&parent, &session, &spec).expect("opens");
    let run_id = handle.run.0.to_string();

    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &parent),
            &serde_json::json!({
                "resume": run_id,
                "spec": { "nodes": [{ "id": "a", "task": "a DIFFERENT task" }] },
            }),
        )
        .expect("settles with a refusal");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "a digest conflict refuses: {outcome:?}"
    );
    assert!(
        model_text_of(&outcome).contains(&run_id),
        "the refusal names the requested run id: {outcome:?}"
    );
}

/// The crate doc promises per-node outcomes in the result — the model
/// needs them to know what a failed run actually did. They exist in the
/// ledger events; the result must surface them.
#[test]
fn the_result_lists_per_node_outcomes() {
    let (tool, _sessions, session) = tool_with(Arc::new(InMemorySink::new()), Arc::new(OkChild));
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
    let value = value_of(&outcome);
    let nodes = value["nodes"].as_array().expect("per-node outcomes");
    assert_eq!(nodes.len(), 2, "both nodes reported: {value}");
    assert_eq!(nodes[0]["node"].as_str(), Some("a"));
    assert_eq!(nodes[0]["outcome"].as_str(), Some("Completed"));
    assert_eq!(nodes[1]["node"].as_str(), Some("b"));
    assert_eq!(nodes[1]["outcome"].as_str(), Some("Completed"));

    // A failed run names the failed node and why.
    let (tool, _sessions, session) =
        tool_with(Arc::new(InMemorySink::new()), Arc::new(FailingChild));
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({
                "spec": { "nodes": [{ "id": "a", "task": "first" }] }
            }),
        )
        .expect("settles");
    let value = value_of(&outcome);
    let nodes = value["nodes"].as_array().expect("per-node outcomes");
    assert_eq!(
        nodes[0]["outcome"].as_str(),
        Some("Failed"),
        "the failed node's outcome is reported: {value}"
    );
    let detail = nodes[0]["detail"]
        .as_str()
        .expect("a failed node carries why");
    assert!(
        detail.contains("child stopped"),
        "the stop reason reaches the model: {detail}"
    );
}
