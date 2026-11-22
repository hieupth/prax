//! Manager behavior: budgets, lineage ledger, exactly-one settlement.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use prax_contract::orchestration::SubagentStop;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{SessionEventData, SubagentEvent};
use prax_orchestration::manager::{
    ActivationRequest, Budget, ChildOutcome, SubagentError, SubagentManagerService, max_depth,
};
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};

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

/// A child that parks inside `run` until the gate opens, so concurrent
/// starts hold their activation slots at the same time.
struct GatedChild {
    gate: Arc<Gate>,
    entered: Arc<AtomicUsize>,
}

struct Gate {
    open: std::sync::Mutex<bool>,
    signal: std::sync::Condvar,
}

impl Gate {
    fn shut() -> Self {
        Self {
            open: std::sync::Mutex::new(false),
            signal: std::sync::Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut open = self.open.lock().expect("gate lock poisoned");
        while !*open {
            let (guard, wait) = self
                .signal
                .wait_timeout(open, Duration::from_secs(5))
                .expect("gate lock poisoned");
            open = guard;
            if wait.timed_out() {
                break;
            }
        }
    }

    fn release(&self) {
        *self.open.lock().expect("gate lock poisoned") = true;
        self.signal.notify_all();
    }
}

impl ChildExecutor for GatedChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.gate.wait();
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "done".to_owned(),
        }
    }
}

/// Racing `start` calls must observe the concurrency cap as ONE
/// decision: the cap check and the slot reservation are atomic, so with
/// `max_concurrent: 1` exactly one of many simultaneous starts is ever
/// admitted — no matter how the threads interleave.
#[test]
fn concurrent_starts_never_exceed_the_concurrency_cap() {
    const THREADS: usize = 8;
    const ROUNDS: usize = 10;

    for round in 0..ROUNDS {
        let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let session = sessions.create(None, now_millis()).expect("session").id();
        let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
        let budget = Budget {
            max_steps: 4,
            max_concurrent: 1,
        };
        let parent = AgentId(uuid::Uuid::new_v4());
        let gate = Arc::new(Gate::shut());
        let entered = Arc::new(AtomicUsize::new(0));
        let executor: Arc<dyn ChildExecutor> = Arc::new(GatedChild {
            gate: Arc::clone(&gate),
            entered: Arc::clone(&entered),
        });

        let (results_tx, results_rx) = std::sync::mpsc::channel::<bool>();
        // Main joins the barrier so the gate stays shut until every
        // racer is inside `start`.
        let barrier = Arc::new(std::sync::Barrier::new(THREADS + 1));
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let barrier = Arc::clone(&barrier);
            let manager = Arc::clone(&manager);
            let executor = Arc::clone(&executor);
            let results_tx = results_tx.clone();
            let request = ActivationRequest {
                parent: AgentId(parent.0),
                parent_session: SessionId(session.0),
                task: "analyze".to_owned(),
                depth: 0,
                budget,
            };
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let admitted = manager.start(&request, executor.as_ref()).is_ok();
                results_tx.send(admitted).expect("results channel open");
            }));
        }
        drop(results_tx);
        barrier.wait();
        // All racers attempted: refusals already returned, admissions
        // are parked in the gated child. Hold the gate a moment so no
        // admission can settle and free the slot mid-race, then open.
        std::thread::sleep(Duration::from_millis(300));
        gate.release();
        for handle in handles {
            handle.join().expect("start thread");
        }

        let mut admitted = 0;
        while let Ok(flag) = results_rx.recv() {
            if flag {
                admitted += 1;
            }
        }

        assert_eq!(
            entered.load(Ordering::SeqCst),
            admitted,
            "round {round}: every admission entered the child executor"
        );
        assert_eq!(
            admitted, 1,
            "round {round}: a cap of one live child admits exactly one of {THREADS} racers"
        );
    }
}

/// A sink that refuses the next append, to prove a refused ledger write
/// cannot leave a phantom slot consuming the concurrency budget.
struct RefusingOnceSink {
    inner: InMemorySink,
    refuse: AtomicBool,
}

impl EventSink for RefusingOnceSink {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(SessionError::Persistence {
                detail: "forced refusal".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        self.inner.load_lines(session)
    }
}

#[test]
fn refused_ledger_append_leaves_no_phantom_reservation() {
    let sink = Arc::new(RefusingOnceSink {
        inner: InMemorySink::new(),
        refuse: AtomicBool::new(false),
    });
    let durable: Arc<RefusingOnceSink> = Arc::clone(&sink);
    let sessions = Arc::new(SessionCore::new(durable));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = SubagentManagerService::new(Arc::clone(&sessions));
    let parent = AgentId(uuid::Uuid::new_v4());

    sink.refuse.store(true, Ordering::SeqCst);
    let error = manager
        .start(
            &ActivationRequest {
                parent: AgentId(parent.0),
                parent_session: SessionId(session.0),
                task: "analyze".to_owned(),
                depth: 0,
                budget: Budget::default(),
            },
            &InstantChild { output: "x" },
        )
        .expect_err("the refused append surfaces");
    assert!(matches!(error, SubagentError::Session(_)), "got {error:?}");
    assert_eq!(
        manager.live_count(&parent),
        0,
        "the failed activation must not consume the concurrency budget"
    );

    // The budget is intact: the next start runs normally.
    manager
        .start(
            &ActivationRequest {
                parent: AgentId(parent.0),
                parent_session: SessionId(session.0),
                task: "analyze".to_owned(),
                depth: 0,
                budget: Budget::default(),
            },
            &InstantChild { output: "y" },
        )
        .expect("the retry runs");
}
