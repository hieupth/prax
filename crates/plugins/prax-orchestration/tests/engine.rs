//! Engine behavior: DAGs execute through the manager, terminals are
//! exact, resume reuses proven settlements.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::orchestration::{SubagentStop, WorkflowStop};
use prax_contract::session::{AgentId, SessionId};
use prax_orchestration::dag::WorkflowSpec;
use prax_orchestration::engine::{EngineConfig, WorkflowEngine};
use prax_orchestration::manager::{ChildOutcome, SubagentManagerService};
use prax_orchestration::run::WorkflowService;
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

struct AlwaysOk {
    runs: AtomicUsize,
}

impl ChildExecutor for AlwaysOk {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: format!("done: {}", job.request.task),
        }
    }
}

struct FailsNode {
    fail_on: String,
}

impl ChildExecutor for FailsNode {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        if job.request.task.contains(&self.fail_on) {
            return ChildOutcome {
                activation: job.activation,
                stop: SubagentStop::Error,
                output: "node failed".to_owned(),
            };
        }
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "ok".to_owned(),
        }
    }
}

fn dag(nodes: serde_json::Value) -> WorkflowSpec {
    let mut object = serde_json::Map::new();
    object.insert("nodes".to_owned(), nodes);
    WorkflowSpec::from_value(&serde_json::Value::Object(object)).expect("valid spec")
}

fn engine_with(executor: Arc<dyn ChildExecutor>) -> (WorkflowEngine, Arc<SessionCore>, SessionId) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(runs, manager, executor, EngineConfig { width: 2 });
    (engine, sessions, session)
}

#[test]
fn parallel_then_join_completes_every_node_once() {
    let counter = Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    });
    let shared: Arc<AlwaysOk> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "build", "depends_on": ["a"] },
        { "id": "c", "task": "test", "depends_on": ["a"] },
        { "id": "d", "task": "summarize", "depends_on": ["b", "c"] },
    ]));

    let stop = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes");
    assert_eq!(stop, WorkflowStop::Completed);
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        4,
        "every node ran once"
    );

    // The ledger tells the whole story: started, 4 nodes, settled.
    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(tags.first().map(String::as_str), Some("workflow/started"));
    assert_eq!(tags.last().map(String::as_str), Some("workflow/settled"));
    assert_eq!(
        tags.iter()
            .filter(|tag| tag.as_str() == "workflow/node-settled")
            .count(),
        4
    );
}

#[test]
fn failing_node_settles_the_run_failed() {
    let executor: Arc<dyn ChildExecutor> = Arc::new(FailsNode {
        fail_on: "poison".to_owned(),
    });
    let (engine, _sessions, session) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "poison the well", "depends_on": ["a"] },
    ]));
    let stop = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes to a terminal");
    assert_eq!(stop, WorkflowStop::Failed, "a failed node fails the run");
}

#[test]
fn resume_refuses_a_different_spec_digest() {
    let executor: Arc<dyn ChildExecutor> = Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    });
    let (engine, sessions, session) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([{ "id": "a", "task": "one" }]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    let other = dag(serde_json::json!([{ "id": "a", "task": "DIFFERENT" }]));
    let result = engine.resume(&parent, &session, &other, &handle);
    assert!(result.is_err(), "digest conflict must refuse");
    let _ = sessions;
}

/// RED-TEAM: a settlement used to carry a freshly minted uuid no reader
/// could map back to the spec, with the DAG node id smuggled into the
/// `detail` text (`node `poison`: reason`). `node` now IS the DAG node
/// id and `detail` keeps only the stop reason. Asserted through the
/// wire shape, so the uuid shape cannot hide behind the newtype.
#[test]
fn a_node_settlement_carries_the_dag_node_id_and_only_the_reason() {
    let executor: Arc<dyn ChildExecutor> = Arc::new(FailsNode {
        fail_on: "poison".to_owned(),
    });
    let (engine, sessions, session) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "poison", "task": "poison the well", "depends_on": ["a"] },
    ]));
    let stop = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes to a terminal");
    assert_eq!(stop, WorkflowStop::Failed);

    let events = sessions.open(&session).expect("opens").events(None);
    let settlements: Vec<serde_json::Value> = events
        .iter()
        .filter(|event| prax_contract::wire::tag_of(&event.data) == "workflow/node-settled")
        .map(|event| serde_json::to_value(&event.data).expect("settlement serializes"))
        .collect();
    assert_eq!(settlements.len(), 2, "both nodes settled: {settlements:?}");

    let completed = &settlements[0];
    assert_eq!(
        completed["Workflow"]["NodeSettled"]["node"].as_str(),
        Some("a"),
        "the completion names its DAG node: {completed}"
    );
    assert!(
        completed["Workflow"]["NodeSettled"]["detail"].is_null(),
        "a clean completion carries no story: {completed}"
    );

    let failed = &settlements[1];
    assert_eq!(
        failed["Workflow"]["NodeSettled"]["node"].as_str(),
        Some("poison"),
        "the failed settlement names its DAG node: {failed}"
    );
    let detail = failed["Workflow"]["NodeSettled"]["detail"]
        .as_str()
        .expect("a failed settlement carries a reason");
    assert!(
        detail.contains("child stopped"),
        "the stop reason survives: {detail}"
    );
    assert!(
        !detail.contains("node `"),
        "the node id is not duplicated into detail: {detail}"
    );
}
