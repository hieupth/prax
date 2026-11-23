//! Engine behavior: DAGs execute through the manager, terminals are
//! exact, resume reuses proven settlements.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use prax_contract::orchestration::{SubagentStop, WorkflowRunId, WorkflowStop};
use prax_contract::session::{
    AgentId, SessionEventData, SessionId, SessionStore, WorkflowEvent, WorkflowNodeOutcome,
};
use prax_orchestration::dag::WorkflowSpec;
use prax_orchestration::engine::{EngineConfig, WorkflowEngine};
use prax_orchestration::manager::{ChildOutcome, SubagentManagerService};
use prax_orchestration::run::WorkflowService;
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};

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

/// Counts activations and logs the task each child ran, so resume tests
/// can assert WHICH nodes executed, not just how many.
#[derive(Default)]
struct RecordingExecutor {
    runs: AtomicUsize,
    tasks: Mutex<Vec<String>>,
}

impl ChildExecutor for RecordingExecutor {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.tasks
            .lock()
            .expect("task log poisoned")
            .push(job.request.task.clone());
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

fn engine_with(
    executor: Arc<dyn ChildExecutor>,
) -> (
    WorkflowEngine,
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
        executor,
        EngineConfig { width: 2 },
    );
    (engine, sessions, session, runs)
}

#[test]
fn parallel_then_join_completes_every_node_once() {
    let counter = Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    });
    let shared: Arc<AlwaysOk> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, _runs) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "build", "depends_on": ["a"] },
        { "id": "c", "task": "test", "depends_on": ["a"] },
        { "id": "d", "task": "summarize", "depends_on": ["b", "c"] },
    ]));

    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes");
    assert_eq!(outcome.stop, WorkflowStop::Completed);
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
    let (engine, _sessions, session, _runs) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "poison the well", "depends_on": ["a"] },
    ]));
    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes to a terminal");
    assert_eq!(
        outcome.stop,
        WorkflowStop::Failed,
        "a failed node fails the run"
    );
}

#[test]
fn resume_refuses_a_different_spec_digest() {
    let executor: Arc<dyn ChildExecutor> = Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    });
    let (engine, sessions, session, _runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([{ "id": "a", "task": "one" }]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    let other = dag(serde_json::json!([{ "id": "a", "task": "DIFFERENT" }]));
    let result = engine.resume(&parent, &session, &other, &handle.run);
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
    let (engine, sessions, session, _runs) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "poison", "task": "poison the well", "depends_on": ["a"] },
    ]));
    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes to a terminal");
    assert_eq!(outcome.stop, WorkflowStop::Failed);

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

/// RED-TEAM (finding #54 residue): resume used to COUNT node settlements
/// and replay the deterministic wave schedule — "the first `n`
/// settlements were the schedule's first `n` nodes". This ledger lies to
/// a counter: two settlements recorded, but their REAL node ids (`b`,
/// `c`) are not the schedule's first two (`a`, `b`), and one is a gap
/// (`a` never settled). A count-based resume would re-execute the
/// already-settled `c` and silently skip the never-run `a`. The
/// event-based resume reads the real ids and runs exactly the unsettled
/// nodes.
#[test]
fn resume_rebuilds_the_settled_set_from_real_node_ids() {
    let counter = Arc::new(RecordingExecutor::default());
    let shared: Arc<RecordingExecutor> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "build", "depends_on": ["a"] },
        { "id": "c", "task": "test", "depends_on": ["a"] },
        { "id": "d", "task": "summarize", "depends_on": ["b", "c"] },
    ]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    // The crash artifact: `b` and `c` settled, out of schedule order,
    // with a gap at `a`. The count says 2; the real ids say {b, c}.
    for id in ["b", "c"] {
        runs.settle_node(
            &handle,
            id,
            WorkflowNodeOutcome::Completed,
            None,
            now_millis(),
        )
        .expect("node settles");
    }

    let outcome = engine
        .resume(&parent, &session, &spec, &handle.run)
        .expect("resumes");
    assert_eq!(outcome.stop, WorkflowStop::Completed);
    // Wave children run concurrently, so the task log's ORDER belongs
    // to the scheduler; the contract is the SET — exactly these nodes
    // ran, none else.
    let mut tasks = counter.tasks.lock().expect("task log poisoned").clone();
    tasks.sort();
    assert_eq!(
        tasks,
        vec!["analyze".to_owned(), "summarize".to_owned()],
        "resume runs exactly the unsettled nodes — never the settled b/c, never count-replayed guesses"
    );
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        2,
        "two children, not a replay"
    );

    // The ledger tells one complete story: b, c from the crash, then a
    // and d from the resume — each node settled exactly once.
    let events = sessions.open(&session).expect("opens").events(None);
    let settled_ids: Vec<String> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::NodeSettled { node, .. }) => {
                Some(node.0.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        settled_ids,
        vec![
            "b".to_owned(),
            "c".to_owned(),
            "a".to_owned(),
            "d".to_owned()
        ],
        "the resumed run settles only the nodes that had not settled: {settled_ids:?}"
    );
}

/// A run that already recorded its terminal is resume-idempotent: the
/// recorded terminal comes back untouched — no child runs, no second
/// `workflow/settled` appended. A count-based resume cannot tell
/// "already settled" from "interrupted": it re-derives the schedule and
/// re-appends the terminal.
#[test]
fn fully_settled_run_resumes_to_the_recorded_terminal_without_executing() {
    let counter = Arc::new(RecordingExecutor::default());
    let shared: Arc<RecordingExecutor> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "summarize", "depends_on": ["a"] },
    ]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    runs.settle_node(
        &handle,
        "a",
        WorkflowNodeOutcome::Completed,
        None,
        now_millis(),
    )
    .expect("a settles");
    runs.settle_node(
        &handle,
        "b",
        WorkflowNodeOutcome::Completed,
        None,
        now_millis(),
    )
    .expect("b settles");
    runs.settle_run(&handle, WorkflowStop::Completed, now_millis())
        .expect("run settles");

    let outcome = engine
        .resume(&parent, &session, &spec, &handle.run)
        .expect("resumes");
    assert_eq!(
        outcome.stop,
        WorkflowStop::Completed,
        "the recorded terminal"
    );
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        0,
        "nothing re-executes"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    let terminals = events
        .iter()
        .filter(|event| prax_contract::wire::tag_of(&event.data) == "workflow/settled")
        .count();
    assert_eq!(
        terminals, 1,
        "the recorded terminal is returned, not re-appended"
    );
}

/// A settlement recorded `Failed` is NOT a proven-settled node — a
/// count-based resume reused it and silently skipped the failed node;
/// the event-based resume re-runs it.
#[test]
fn resume_reruns_a_node_whose_settlement_failed() {
    let counter = Arc::new(RecordingExecutor::default());
    let shared: Arc<RecordingExecutor> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "build", "depends_on": ["a"] },
        { "id": "c", "task": "test", "depends_on": ["a"] },
    ]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    // The crash artifact: `a` completed, `b` failed, and the run died
    // before any terminal landed — two settlements, one of them a
    // failure.
    runs.settle_node(
        &handle,
        "a",
        WorkflowNodeOutcome::Completed,
        None,
        now_millis(),
    )
    .expect("a settles");
    runs.settle_node(
        &handle,
        "b",
        WorkflowNodeOutcome::Failed,
        Some("child stopped".to_owned()),
        now_millis(),
    )
    .expect("b settles");

    let outcome = engine
        .resume(&parent, &session, &spec, &handle.run)
        .expect("resumes");
    assert_eq!(
        outcome.stop,
        WorkflowStop::Completed,
        "the re-run b completes"
    );
    let mut tasks = counter.tasks.lock().expect("task log poisoned").clone();
    tasks.sort();
    assert_eq!(
        tasks,
        vec!["build".to_owned(), "test".to_owned()],
        "the failed b re-runs, the settled a does not, c runs once"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    let b_outcomes: Vec<WorkflowNodeOutcome> =
        events
            .iter()
            .filter_map(|event| match &event.data {
                SessionEventData::Workflow(WorkflowEvent::NodeSettled {
                    node, outcome, ..
                }) if node.0 == "b" => Some(*outcome),
                _ => None,
            })
            .collect();
    assert_eq!(
        b_outcomes,
        vec![WorkflowNodeOutcome::Failed, WorkflowNodeOutcome::Completed],
        "the ledger records the failure, then the retry completing: {b_outcomes:?}"
    );
}

/// A run that recorded a FINAL terminal (cancelled, reconciled away)
/// while nodes remain unsettled refuses to resume: its story ended —
/// continuing would contradict the ledger. A `Failed` terminal is not
/// final in this sense: a failed run with unsettled nodes RESUMES (the
/// failed node re-runs; its completed siblings never do), which is the
/// same-run retry path the sibling-settling fix serves.
#[test]
fn a_settled_run_with_unsettled_nodes_refuses_resume() {
    let counter = Arc::new(RecordingExecutor::default());
    let shared: Arc<RecordingExecutor> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, _sessions, session, runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "summarize", "depends_on": ["a"] },
    ]));
    let handle = engine
        .runs_open_for_test(&parent, &session, &spec)
        .expect("opens");
    runs.settle_node(
        &handle,
        "a",
        WorkflowNodeOutcome::Completed,
        None,
        now_millis(),
    )
    .expect("a settles");
    runs.settle_run(&handle, WorkflowStop::Cancelled, now_millis())
        .expect("run settles");

    let result = engine.resume(&parent, &session, &spec, &handle.run);
    let error = result.expect_err("a settled run refuses re-resume");
    assert!(
        error.to_string().contains("already settled"),
        "the refusal names the recorded terminal: {error}"
    );
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        0,
        "the refusal executes nothing"
    );
}

// ---------------------------------------------------------------------------
// Round 2 (fix2-engine-truths): `width` must produce REAL overlap, and
// a refused node settlement after the child ran must settle
// `NeedsReconciliation`.
// ---------------------------------------------------------------------------

/// A child executor that holds every child at a rendezvous until
/// `required` children are in flight at once, recording the maximum
/// observed in-flight count. Two phases, so the proof is deterministic:
/// phase 1 waits for the required in-flight count, phase 2 holds every
/// child there until ALL of them have observed it — an early exit can
/// never hide the overlap from a slower sibling (a plain barrier would:
/// one child could decrement and finish before another re-reads the
/// counter). A sequential engine therefore fails CLEANLY at the
/// deadline instead of deadlocking, and a concurrent engine always
/// records `max == required`.
struct OverlapProbe {
    required: usize,
    in_flight: AtomicUsize,
    observed: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl OverlapProbe {
    fn new(required: usize) -> Self {
        Self {
            required,
            in_flight: AtomicUsize::new(0),
            observed: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        }
    }
}

impl ChildExecutor for OverlapProbe {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        let entered = Instant::now();
        let deadline = entered + Duration::from_secs(5);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        // Phase 1: wait for the required in-flight count.
        while self.in_flight.load(Ordering::SeqCst) < self.required {
            if Instant::now() >= deadline {
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                return ChildOutcome {
                    activation: job.activation,
                    stop: SubagentStop::Error,
                    output: "rendezvous timed out: the children never overlapped".to_owned(),
                };
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Phase 2: this child SAW the overlap; hold until every child
        // has seen it too, then (and only then) leave the counter.
        self.observed.fetch_add(1, Ordering::SeqCst);
        while self.observed.load(Ordering::SeqCst) < self.required && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "overlapped".to_owned(),
        }
    }
}

/// `width = 2` with two independent nodes must run the two children AT
/// THE SAME TIME. The engine used to collect a width-bounded wave and
/// then run it in a sequential `for` loop, so `width = 1` and
/// `width = N` were byte-identical. This test fails on that engine (the
/// first child waits alone at the rendezvous until its deadline) and
/// passes only when both children are genuinely in flight together.
#[test]
fn width_two_actually_overlaps_children() {
    let probe = Arc::new(OverlapProbe::new(2));
    let shared: Arc<OverlapProbe> = Arc::clone(&probe);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, _runs) = engine_with(executor);
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "left" },
        { "id": "b", "task": "right" },
    ]));

    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("executes to a terminal");

    assert_eq!(
        outcome.stop,
        WorkflowStop::Completed,
        "both children met the two-way rendezvous"
    );
    assert_eq!(
        probe.max_in_flight.load(Ordering::SeqCst),
        2,
        "two children were in flight simultaneously"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    let settled: Vec<&str> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::NodeSettled {
                node,
                outcome: WorkflowNodeOutcome::Completed,
                ..
            }) => Some(node.0.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        settled,
        vec!["a", "b"],
        "both nodes settled completed, in wave order: {settled:?}"
    );
}

/// Refuses exactly one append: the node settlement at `refuse_index`
/// (counting ONLY node-settlement batches, so the injection stays
/// deterministic against the subagent lineage events the manager
/// appends around each settlement).
struct RefuseNthNodeSettlement {
    inner: InMemorySink,
    node_settlements_seen: AtomicUsize,
    refuse_index: usize,
}

impl EventSink for RefuseNthNodeSettlement {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let is_node_settlement = lines
            .iter()
            .any(|line| line.contains("workflow/node-settled"));
        if is_node_settlement {
            let index = self.node_settlements_seen.fetch_add(1, Ordering::SeqCst);
            if index == self.refuse_index {
                return Err(SessionError::Persistence {
                    detail: "forced refusal of a node settlement".to_owned(),
                });
            }
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        self.inner.load_lines(session)
    }
}

/// A node whose child's EFFECT ran but whose `workflow/node-settled`
/// append was refused must settle the run `NeedsReconciliation` — the
/// effect cannot be un-run and no outcome may be invented. The engine
/// used to return a bare engine error here, leaving the run with NO
/// terminal at all; the ledger then claimed nothing, and
/// `WorkflowStop::NeedsReconciliation` (which the docs promise as the
/// recovery surface) was unreachable.
#[test]
fn settle_failure_after_effect_produces_needs_reconciliation() {
    let sink = Arc::new(RefuseNthNodeSettlement {
        inner: InMemorySink::new(),
        node_settlements_seen: AtomicUsize::new(0),
        // a settles (index 0 passes); b's child RUNS, then b's record
        // (index 1) is refused; the run terminal must still land.
        refuse_index: 1,
    });
    let store: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session = store.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&store)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&store)));
    let counter = Arc::new(RecordingExecutor::default());
    let shared: Arc<RecordingExecutor> = Arc::clone(&counter);
    let engine = WorkflowEngine::new(
        Arc::clone(&runs),
        manager,
        shared,
        EngineConfig { width: 2 },
    );
    let spec = dag(serde_json::json!([
        { "id": "a", "task": "analyze" },
        { "id": "b", "task": "publish", "depends_on": ["a"] },
    ]));

    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("the run settles to a terminal even when a record append is refused");

    assert_eq!(
        outcome.stop,
        WorkflowStop::NeedsReconciliation,
        "b's effect ran; its refused record settles the run NeedsReconciliation"
    );
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        2,
        "both children ran — b's effect happened before its record was refused"
    );

    let events = store.open(&session).expect("opens").events(None);
    let terminals: Vec<WorkflowStop> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::Settled { stop, .. }) => Some(*stop),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals,
        vec![WorkflowStop::NeedsReconciliation],
        "exactly one terminal lands in the ledger, and it is NeedsReconciliation: {terminals:?}"
    );
    let settled: Vec<&str> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::NodeSettled { node, .. }) => {
                Some(node.0.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        settled,
        vec!["a"],
        "a's record landed; b's refused record leaves no settlement — the terminal says reconcile: {settled:?}"
    );
}

// ---------------------------------------------------------------------------
// Round 3 (fix3-orchestration): a failed wave settles its completed
// siblings, and an unusable width is refused instead of hung.
// ---------------------------------------------------------------------------

/// A concurrent wave that loses a node must still settle its COMPLETED
/// siblings before the run stops: their children already ran, so a
/// same-spec retry that re-executes them repeats real effects. The
/// `Failed` terminal semantics stay; the completed sibling keeps a
/// proven `Completed` settlement that the resume reuses.
#[test]
fn a_failed_wave_settles_its_completed_siblings_before_stopping() {
    let executor: Arc<dyn ChildExecutor> = Arc::new(FailsNode {
        fail_on: "poison".to_owned(),
    });
    let (engine, sessions, session, runs) = engine_with(executor);
    let parent = AgentId(uuid::Uuid::new_v4());
    // `poison` lists FIRST in spec order, so it settles first in wave
    // order — exactly where the old early-return dropped its sibling.
    let spec = dag(serde_json::json!([
        { "id": "root", "task": "analyze" },
        { "id": "poison", "task": "poison the well", "depends_on": ["root"] },
        { "id": "sibling", "task": "harmless work", "depends_on": ["root"] },
    ]));
    let outcome = engine
        .execute(&parent, &session, &spec)
        .expect("executes to a terminal");
    assert_eq!(
        outcome.stop,
        WorkflowStop::Failed,
        "the failure stays terminal"
    );

    let run = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .find_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::Started { run, .. }) => Some(run.0),
            _ => None,
        })
        .expect("the run started");
    let settled: Vec<(String, WorkflowNodeOutcome)> = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Workflow(WorkflowEvent::NodeSettled { node, outcome, .. }) => {
                Some((node.0.clone(), *outcome))
            }
            _ => None,
        })
        .collect();
    assert!(
        settled.contains(&("sibling".to_owned(), WorkflowNodeOutcome::Completed)),
        "the completed sibling of the failed wave is settled, not dropped: {settled:?}"
    );

    // The retry is a fresh engine over the same ledger (a restarted
    // process resuming the interrupted run).
    let retry = Arc::new(RecordingExecutor::default());
    let retry_shared: Arc<RecordingExecutor> = Arc::clone(&retry);
    let retry_executor: Arc<dyn ChildExecutor> = retry_shared;
    let retry_engine = WorkflowEngine::new(
        Arc::clone(&runs),
        Arc::new(SubagentManagerService::new(Arc::clone(&sessions))),
        retry_executor,
        EngineConfig { width: 2 },
    );
    let outcome = retry_engine
        .resume(&parent, &session, &spec, &WorkflowRunId(run))
        .expect("resumes");
    assert_eq!(outcome.stop, WorkflowStop::Completed);
    let tasks = retry.tasks.lock().expect("task log poisoned").clone();
    assert_eq!(
        tasks,
        vec!["poison the well".to_owned()],
        "only the failed node re-runs — the sibling's completed effect is never re-executed: {tasks:?}"
    );
}

/// `width = 0` can never admit a node: the wave loop would spin forever
/// on an empty wave. The engine refuses the unusable config up front —
/// before anything is ledgered — instead of hanging the run.
#[test]
fn a_zero_width_engine_is_refused_not_hung() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions)));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let engine = WorkflowEngine::new(
        runs,
        manager,
        Arc::new(AlwaysOk {
            runs: AtomicUsize::new(0),
        }),
        EngineConfig { width: 0 },
    );
    let result = engine.execute(
        &AgentId(uuid::Uuid::new_v4()),
        &session,
        &dag(serde_json::json!([{ "id": "a", "task": "one" }])),
    );
    let error = result.expect_err("width 0 is refused, never hung");
    assert!(
        error.to_string().contains("width"),
        "the refusal names the unusable width: {error}"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    assert!(
        !events
            .iter()
            .any(|event| prax_contract::wire::tag_of(&event.data) == "workflow/started"),
        "the refusal lands before anything is ledgered"
    );
}

// ---------------------------------------------------------------------------
// Round 3 (fix3-orchestration): the workflow surface answers to the same
// child ceiling as the `task` tool.
// ---------------------------------------------------------------------------

/// A ceiling seam that refuses every child delegation.
struct DenyCeiling;

impl prax_contract::tool::ChildCeiling for DenyCeiling {
    fn ceiling(
        &self,
        _tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        prax_contract::tool::GateVerdict::Deny {
            reason: "the ceiling refuses".to_owned(),
        }
    }
}

/// A ceiling seam that admits every child delegation (the positive
/// control).
struct AllowCeiling;

impl prax_contract::tool::ChildCeiling for AllowCeiling {
    fn ceiling(
        &self,
        _tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        prax_contract::tool::GateVerdict::Allow
    }
}

/// Workflow nodes are child activations: the SAME ceiling that gates the
/// `task` tool must gate the engine's node admission. The engine used to
/// admit child nodes with NO ceiling check, so the workflow surface
/// bypassed the delegation policy entirely. A denying ceiling refuses
/// the run before anything executes or is ledgered.
#[test]
fn workflow_node_admission_answers_to_the_child_ceiling() {
    let counter = Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    });
    let shared: Arc<AlwaysOk> = Arc::clone(&counter);
    let executor: Arc<dyn ChildExecutor> = shared;
    let (engine, sessions, session, _runs) = engine_with(executor);
    let engine = engine.with_ceiling(Arc::new(DenyCeiling));
    let spec = dag(serde_json::json!([{ "id": "a", "task": "one" }]));

    let result = engine.execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec);
    let error = result.expect_err("a denied ceiling refuses the run");
    assert!(
        error.to_string().contains("the ceiling refuses"),
        "the policy's reason surfaces: {error}"
    );
    assert_eq!(
        counter.runs.load(Ordering::SeqCst),
        0,
        "the refusal executes no children"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    assert!(
        !events
            .iter()
            .any(|event| prax_contract::wire::tag_of(&event.data) == "workflow/started"),
        "the refusal lands before anything is ledgered"
    );

    // Positive control: the same spec under an allowing ceiling runs.
    let (engine, _sessions, session, _runs) = engine_with(Arc::new(AlwaysOk {
        runs: AtomicUsize::new(0),
    }));
    let engine = engine.with_ceiling(Arc::new(AllowCeiling));
    let outcome = engine
        .execute(&AgentId(uuid::Uuid::new_v4()), &session, &spec)
        .expect("an allowing ceiling admits the run");
    assert_eq!(outcome.stop, WorkflowStop::Completed);
}
