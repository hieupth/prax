//! Manager behavior: budgets, lineage ledger, exactly-one settlement.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use prax_contract::orchestration::{ActivationId, InterruptRefused, SubagentStop};
use prax_contract::session::{AgentId, SessionId};
use prax_contract::session::{SessionEventData, SessionStore, SubagentEvent};
use prax_orchestration::manager::{
    ActivationRequest, Budget, ChildOutcome, InterruptReport, SubagentError,
    SubagentManagerService, max_depth,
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

fn rig() -> (Arc<dyn SessionStore>, SubagentManagerService, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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
        route: None,
        allowed_tools: None,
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
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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
                route: None,
                allowed_tools: None,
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

/// A child that arms the sink's one refusal as it runs: the activated
/// append (before the child) lands, the settled append (after it) is
/// refused — exactly the fault window the settle path must survive.
struct ArmAndRefuseSettle {
    sink: Arc<RefusingOnceSink>,
}

impl ChildExecutor for ArmAndRefuseSettle {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.sink.refuse.store(true, Ordering::SeqCst);
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "x".to_owned(),
        }
    }
}

/// AUDIT BEFORE MUTATION: a refused settle append leaves memory honest —
/// the activation stays unsettled and live, and a retry can still
/// ledger the terminal. Flagging settled BEFORE the append (the old
/// order) permanently lost the terminal event while memory claimed
/// settled: no retry, no durable record, ever.
#[test]
fn settle_append_failure_leaves_the_flag_unset() {
    let sink = Arc::new(RefusingOnceSink {
        inner: InMemorySink::new(),
        refuse: AtomicBool::new(false),
    });
    let durable: Arc<RefusingOnceSink> = Arc::clone(&sink);
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(durable));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = SubagentManagerService::new(Arc::clone(&sessions));
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut request = request(&session, 0, Budget::default());
    request.parent = AgentId(parent.0);

    let arming: Arc<dyn ChildExecutor> = Arc::new(ArmAndRefuseSettle {
        sink: Arc::clone(&sink),
    });
    let error = manager
        .start(&request, arming.as_ref())
        .expect_err("the settle append is refused");
    assert!(matches!(error, SubagentError::Session(_)), "got {error:?}");

    // Only the activated event landed; the terminal never did.
    let events = sessions.open(&session).expect("opens").events(None);
    assert_eq!(events.len(), 1, "a refused settle must not half-land");

    // Memory stays honest: unsettled, still live — and settable again.
    let activation = live_activation_of(&sessions, &session);
    assert!(
        !manager.is_settled(&activation),
        "a refused settle must not flag memory settled"
    );
    assert_eq!(
        manager.live_count(&parent),
        1,
        "the activation is still live"
    );

    manager
        .settle(
            ChildOutcome {
                activation: activation.clone(),
                stop: SubagentStop::Completed,
                output: "x".to_owned(),
            },
            now_millis(),
        )
        .expect("the retry ledgers the terminal");
    let events = sessions.open(&session).expect("opens").events(None);
    assert_eq!(events.len(), 2, "the retry's terminal landed");
    assert!(manager.is_settled(&activation), "the retry settled");
}

#[test]
fn refused_ledger_append_leaves_no_phantom_reservation() {
    let sink = Arc::new(RefusingOnceSink {
        inner: InMemorySink::new(),
        refuse: AtomicBool::new(false),
    });
    let durable: Arc<RefusingOnceSink> = Arc::clone(&sink);
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(durable));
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
                route: None,
                allowed_tools: None,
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
                route: None,
                allowed_tools: None,
            },
            &InstantChild { output: "y" },
        )
        .expect("the retry runs");
}

/// A child that parks on a gate mid-run and records what the job's
/// cancellation token looked like at entry and just before returning.
/// `honors_token` decides whether a flipped token makes the child abort
/// itself (an honoring executor) or race back with its natural stop (an
/// oblivious one).
struct InterruptibleChild {
    gate: Arc<Gate>,
    entered: Arc<AtomicUsize>,
    cancelled_at_entry: Arc<AtomicBool>,
    cancelled_before_return: Arc<AtomicBool>,
    honors_token: bool,
}

impl ChildExecutor for InterruptibleChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.cancelled_at_entry
            .store(job.cancellation.is_cancelled(), Ordering::SeqCst);
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.gate.wait();
        let flipped = job.cancellation.is_cancelled();
        self.cancelled_before_return
            .store(flipped, Ordering::SeqCst);
        let stop = if flipped && self.honors_token {
            SubagentStop::Aborted
        } else {
            SubagentStop::Completed
        };
        ChildOutcome {
            activation: job.activation,
            stop,
            output: "child finished".to_owned(),
        }
    }
}

/// Park the test thread until the gated child is inside `run`.
fn wait_for_entered(entered: &AtomicUsize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never entered its executor"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The activation id the manager ledgered before the child ran — the
/// same durable record a real owner learns the id from.
fn live_activation_of(sessions: &Arc<dyn SessionStore>, session: &SessionId) -> ActivationId {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .iter()
        .find_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Activated { activation, .. }) => {
                Some(ActivationId(activation.0))
            }
            _ => None,
        })
        .expect("the activation is ledgered before the child runs")
}

/// Run `start` on a worker thread: the gated child parks mid-run, so the
/// test can interrupt while the activation is live.
fn start_parked(
    manager: Arc<SubagentManagerService>,
    request: ActivationRequest,
    executor: Arc<dyn ChildExecutor>,
) -> std::sync::mpsc::Receiver<Result<ChildOutcome, SubagentError>> {
    let (results_tx, results_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let outcome = manager.start(&request, executor.as_ref());
        results_tx.send(outcome).expect("results channel open");
    });
    results_rx
}

/// The REAL INTERRUPT contract for owners: the interrupt flips the
/// activation's token and the settle path honors the flip — the single
/// terminal records `Interrupted`, not the natural stop the oblivious
/// child raced back with.
#[test]
fn owner_interrupt_flips_the_token_and_settles_interrupted() {
    let (sessions, manager, session) = rig();
    let manager = Arc::new(manager);
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut request = request(&session, 0, Budget::default());
    request.parent = AgentId(parent.0);

    let gate = Arc::new(Gate::shut());
    let entered = Arc::new(AtomicUsize::new(0));
    let cancelled_at_entry = Arc::new(AtomicBool::new(false));
    let cancelled_before_return = Arc::new(AtomicBool::new(false));
    // An oblivious child: it ignores the token and reports Completed.
    let executor: Arc<dyn ChildExecutor> = Arc::new(InterruptibleChild {
        gate: Arc::clone(&gate),
        entered: Arc::clone(&entered),
        cancelled_at_entry: Arc::clone(&cancelled_at_entry),
        cancelled_before_return: Arc::clone(&cancelled_before_return),
        honors_token: false,
    });

    let outcomes = start_parked(Arc::clone(&manager), request, executor);
    wait_for_entered(&entered);
    assert!(
        !cancelled_at_entry.load(Ordering::SeqCst),
        "a fresh activation starts with an unflipped token"
    );

    // The owner learns the id from the durable ledger, exactly as the
    // shipped control tools do.
    let activation = live_activation_of(&sessions, &session);
    let report = manager
        .interrupt(&activation, &parent)
        .expect("the owning agent may interrupt");
    assert_eq!(report, InterruptReport::Delivered);

    gate.release();
    let outcome = outcomes
        .recv_timeout(Duration::from_secs(5))
        .expect("the child settles after the gate opens")
        .expect("the activation completes");
    assert_eq!(
        outcome.stop,
        SubagentStop::Interrupted,
        "the settle path honors the flipped token over the natural stop"
    );
    assert!(
        cancelled_before_return.load(Ordering::SeqCst),
        "the executor observed the flipped token"
    );
    assert!(manager.is_settled(&activation));

    // The durable ledger records the interrupt, not the natural stop.
    let settled = sessions.open(&session).expect("opens").events(None);
    assert!(matches!(
        &settled[1].data,
        SessionEventData::Subagent(SubagentEvent::Settled { stop, .. })
            if *stop == SubagentStop::Interrupted
    ));
}

/// Unknown and foreign ids deny IDENTICALLY (no existence leak), the
/// denial settles and flips nothing, and the owner can still interrupt
/// afterwards.
#[test]
fn foreign_interrupt_denies_identically_to_unknown() {
    let (sessions, manager, session) = rig();
    let manager = Arc::new(manager);
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut request = request(&session, 0, Budget::default());
    request.parent = AgentId(parent.0);

    let gate = Arc::new(Gate::shut());
    let entered = Arc::new(AtomicUsize::new(0));
    let executor: Arc<dyn ChildExecutor> = Arc::new(InterruptibleChild {
        gate: Arc::clone(&gate),
        entered: Arc::clone(&entered),
        cancelled_at_entry: Arc::new(AtomicBool::new(false)),
        cancelled_before_return: Arc::new(AtomicBool::new(false)),
        honors_token: false,
    });

    let outcomes = start_parked(Arc::clone(&manager), request, executor);
    wait_for_entered(&entered);
    let activation = live_activation_of(&sessions, &session);

    let stranger = AgentId(uuid::Uuid::new_v4());
    let foreign = manager
        .interrupt(&activation, &stranger)
        .expect_err("a foreign id denies");
    let unknown = manager
        .interrupt(&ActivationId(uuid::Uuid::new_v4()), &stranger)
        .expect_err("an unknown id denies");
    let unknown_to_owner = manager
        .interrupt(&ActivationId(uuid::Uuid::new_v4()), &parent)
        .expect_err("an unknown id denies its owner too");
    assert!(matches!(foreign, InterruptRefused), "got {foreign:?}");
    assert_eq!(
        foreign, unknown,
        "foreign and unknown deny identically — no existence leak"
    );
    assert_eq!(foreign, unknown_to_owner);
    assert!(
        !manager.is_settled(&activation),
        "the denial must not settle the activation"
    );

    // The denied probes flipped nothing: the owner can still interrupt.
    assert_eq!(
        manager
            .interrupt(&activation, &parent)
            .expect("the owning agent may interrupt"),
        InterruptReport::Delivered
    );
    gate.release();
    let outcome = outcomes
        .recv_timeout(Duration::from_secs(5))
        .expect("the child settles")
        .expect("the activation completes");
    assert_eq!(
        outcome.stop,
        SubagentStop::Interrupted,
        "the owner's late interrupt settles Interrupted"
    );
}

/// Interrupting an already-settled activation is an honest idempotent
/// no-op: no error, no extra ledger write, the natural stop stands.
#[test]
fn settled_interrupt_is_an_idempotent_noop() {
    let (sessions, manager, session) = rig();
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut request = request(&session, 0, Budget::default());
    request.parent = AgentId(parent.0);
    let outcome = manager
        .start(&request, &InstantChild { output: "done" })
        .expect("completes");
    let before = sessions.open(&session).expect("opens").events(None);

    assert_eq!(
        manager
            .interrupt(&outcome.activation, &parent)
            .expect("settled is not an error"),
        InterruptReport::AlreadySettled
    );
    assert_eq!(
        manager
            .interrupt(&outcome.activation, &parent)
            .expect("idempotent"),
        InterruptReport::AlreadySettled
    );

    let after = sessions.open(&session).expect("opens").events(None);
    assert_eq!(after.len(), before.len(), "the no-op writes nothing");
    assert!(matches!(
        &after[1].data,
        SessionEventData::Subagent(SubagentEvent::Settled { stop, .. })
            if *stop == SubagentStop::Completed
    ));
}

/// The gated child executor OBSERVES the cancellation token: the job
/// threads it, so an honoring executor sees the mid-run flip and aborts
/// itself — and the settle path still records the interrupt, because the
/// flipped token decides the terminal.
#[test]
fn gated_child_executor_observes_the_cancellation_token() {
    let (sessions, manager, session) = rig();
    let manager = Arc::new(manager);
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut request = request(&session, 0, Budget::default());
    request.parent = AgentId(parent.0);

    let gate = Arc::new(Gate::shut());
    let entered = Arc::new(AtomicUsize::new(0));
    let cancelled_at_entry = Arc::new(AtomicBool::new(false));
    let cancelled_before_return = Arc::new(AtomicBool::new(false));
    // An honoring executor: on seeing the flip it abandons its natural
    // stop and aborts itself.
    let executor: Arc<dyn ChildExecutor> = Arc::new(InterruptibleChild {
        gate: Arc::clone(&gate),
        entered: Arc::clone(&entered),
        cancelled_at_entry: Arc::clone(&cancelled_at_entry),
        cancelled_before_return: Arc::clone(&cancelled_before_return),
        honors_token: true,
    });

    let outcomes = start_parked(Arc::clone(&manager), request, executor);
    wait_for_entered(&entered);
    assert!(
        !cancelled_at_entry.load(Ordering::SeqCst),
        "the token reaches the executor unflipped at entry"
    );

    let activation = live_activation_of(&sessions, &session);
    assert_eq!(
        manager
            .interrupt(&activation, &parent)
            .expect("the owning agent may interrupt"),
        InterruptReport::Delivered
    );

    gate.release();
    let outcome = outcomes
        .recv_timeout(Duration::from_secs(5))
        .expect("the child settles")
        .expect("the activation completes");
    assert!(
        cancelled_before_return.load(Ordering::SeqCst),
        "the executor observed the mid-run flip"
    );
    assert_eq!(
        outcome.stop,
        SubagentStop::Interrupted,
        "the flipped token decides the terminal — the interrupt, not the child's own abort"
    );

    // Exactly one settled event, recorded as the interrupt.
    let events = sessions.open(&session).expect("opens").events(None);
    assert_eq!(events.len(), 2, "activated, then settled — nothing else");
    assert!(matches!(
        &events[1].data,
        SessionEventData::Subagent(SubagentEvent::Settled { stop, .. })
            if *stop == SubagentStop::Interrupted
    ));
}

/// The child agent the manager created for the `index`-th activation in
/// the parent's log (index 0 = the first delegation).
fn child_agent_of(sessions: &Arc<dyn SessionStore>, session: &SessionId, index: usize) -> AgentId {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Activated { child, .. }) => {
                let (agent, _) = child;
                Some(AgentId(agent.0))
            }
            _ => None,
        })
        .nth(index)
        .expect("the activation is ledgered")
}

/// A nested delegation at the mounted constant depth, as a re-delegating
/// child actually issues it.
fn child_delegation(parent: &AgentId, session: &SessionId, task: &str) -> ActivationRequest {
    ActivationRequest {
        parent: AgentId(parent.0),
        parent_session: SessionId(session.0),
        task: task.to_owned(),
        depth: 1,
        budget: Budget::default(),
        route: None,
        allowed_tools: None,
    }
}

/// The depth ceiling binds the DERIVED lineage depth, not the mounted
/// tool's constant: a re-delegating child claims the same fixed depth-1
/// its mount passes, but its true depth is its own activation's + 1 —
/// so recursive delegation terminates at the ceiling instead of running
/// away under a depth that never grows.
#[test]
fn delegation_beyond_the_depth_ceiling_is_refused() {
    let (sessions, manager, session) = rig();
    let root = AgentId(uuid::Uuid::new_v4());

    // Level 1: the root's mount passes its constant 1 — true depth 1.
    manager
        .start(
            &child_delegation(&root, &session, "level 1"),
            &InstantChild { output: "one" },
        )
        .expect("level 1 admits");
    let child1 = child_agent_of(&sessions, &session, 0);

    // Level 2: the child re-delegates, claiming the SAME constant 1 —
    // admitted at its honest depth 2.
    manager
        .start(
            &child_delegation(&child1, &session, "level 2"),
            &InstantChild { output: "two" },
        )
        .expect("level 2 admits at the derived depth");
    let child2 = child_agent_of(&sessions, &session, 1);

    // Level 3: still claiming 1 — refused at the derived depth 3, which
    // is the ceiling.
    let error = manager
        .start(&child_delegation(&child2, &session, "level 3"), &NeverRuns)
        .expect_err("the chain terminates at the ceiling");
    assert!(
        matches!(error, SubagentError::DepthCeiling { depth: 3 }),
        "got {error:?}"
    );
}

/// An exhausted step budget refuses at admission: a child that may not
/// take one step must not open and burn the parent's slot — the budget
/// is enforced, not advisory.
#[test]
fn delegation_with_an_exhausted_step_budget_is_refused() {
    let (_sessions, manager, session) = rig();
    let error = manager
        .start(
            &request(
                &session,
                1,
                Budget {
                    max_steps: 0,
                    max_concurrent: 4,
                },
            ),
            &NeverRuns,
        )
        .expect_err("a budget granting no steps refuses");
    assert!(
        matches!(error, SubagentError::StepBudgetExhausted),
        "got {error:?}"
    );
}

/// Records the effective tool allowance each activation's job carried —
/// the set the child turn would advertise and dispatch under.
struct ToolsRecorder {
    seen: Arc<std::sync::Mutex<Vec<Option<Vec<String>>>>>,
}

impl ChildExecutor for ToolsRecorder {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        self.seen
            .lock()
            .expect("seen lock poisoned")
            .push(job.request.allowed_tools.clone());
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "done".to_owned(),
        }
    }
}

/// The tool allowance binds the whole delegation chain: the effective
/// set a child may grant its own children is what the MANAGER recorded
/// for that child, intersected with what the child asks. A restricted
/// child cannot mint a wider grandchild by asking for names it never
/// held, and it cannot mint an unrestricted grandchild by leaving
/// `allowed_tools` out. RED on the old code: the child's request was
/// taken as-is, so the ask escaped the grant entirely.
#[test]
fn a_child_cannot_grant_its_grandchild_more_than_it_holds() {
    let (sessions, manager, session) = rig();
    let root = AgentId(uuid::Uuid::new_v4());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder: Arc<dyn ChildExecutor> = Arc::new(ToolsRecorder {
        seen: Arc::clone(&seen),
    });

    // Level 1: the untracked root stands by its claim, so an
    // unrestricted root's explicit grant passes through as asked.
    let mut child_request = child_delegation(&root, &session, "level 1");
    child_request.allowed_tools = Some(vec!["builtin/read".to_owned()]);
    manager
        .start(&child_request, recorder.as_ref())
        .expect("level 1 admits");
    let child = child_agent_of(&sessions, &session, 0);

    // Level 2a: the child re-delegates asking for a write tool it never
    // held — the ask must be cut to the child's own allowance.
    let mut grand_request = child_delegation(&child, &session, "level 2");
    grand_request.allowed_tools = Some(vec!["builtin/write".to_owned()]);
    manager
        .start(&grand_request, recorder.as_ref())
        .expect("level 2 admits");

    // Level 2b: the child re-delegates with NO restriction at all — the
    // missing allowance must inherit the child's own, never widen.
    let grand_request = child_delegation(&child, &session, "level 2 again");
    manager
        .start(&grand_request, recorder.as_ref())
        .expect("level 2 admits again");

    let seen = seen.lock().expect("seen lock poisoned").clone();
    assert_eq!(
        seen.first(),
        Some(&Some(vec!["builtin/read".to_owned()])),
        "an unrestricted root's explicit grant passes through as asked: {seen:?}"
    );
    assert_eq!(
        seen.get(1),
        Some(&Some(vec![])),
        "the grandchild may call nothing outside the child's own \
         allowance — [builtin/write] ∩ [builtin/read] is empty \
         (RED on the old code: Some([builtin/write])): {seen:?}"
    );
    assert_eq!(
        seen.get(2),
        Some(&Some(vec!["builtin/read".to_owned()])),
        "an unrestricted ask inherits the child's own restriction \
         (RED on the old code: None — unrestricted): {seen:?}"
    );
}

/// Settled activations must not accumulate without bound: once the
/// terminal is durably appended, the ledger IS the record, and the
/// manager keeps only a bounded recent window in memory. RED on the old
/// code: every settled activation stayed in the map forever, so the
/// oldest activation of many still read `is_settled` long past any
/// window and a long-lived serve process grew with every delegation it
/// ever ran.
#[test]
fn settled_activations_do_not_accumulate_without_bound() {
    let (sessions, manager, session) = rig();
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut first = None;
    let mut last = None;
    // 70 sequential settled delegations through one manager (the window
    // is 64: the oldest six must fall out).
    for step in 0..70 {
        let mut one = request(&session, 0, Budget::default());
        one.parent = AgentId(parent.0);
        let outcome = manager
            .start(&one, &InstantChild { output: "x" })
            .expect("the delegation completes");
        if step == 0 {
            first = Some(outcome.activation.clone());
        }
        last = Some(outcome.activation);
    }
    let first = first.expect("the first activation");
    let last = last.expect("the last activation");
    assert!(
        !manager.is_settled(&first),
        "the oldest settled activation fell out of the bounded window \
         (RED on the old code: it stayed forever)"
    );
    assert!(
        manager.is_settled(&last),
        "a recent settled activation still answers honestly"
    );
    // The durable truth survives eviction: every terminal is ledgered —
    // exactly the record the control tools' `status_for` reads to
    // answer honestly for an evicted activation.
    let settled: Vec<ActivationId> = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Settled { activation, .. }) => {
                Some(ActivationId(activation.0))
            }
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 70, "every terminal stays in the ledger");
    assert!(
        settled.iter().any(|id| id.0 == first.0),
        "the evicted activation's terminal is still in the durable ledger"
    );
}

/// The bounded settled window keeps every post-settle answer honest:
/// inside the window a settled activation still reports the idempotent
/// interrupt no-op to its owner (and to nobody else), past the window
/// the manager denies identically to unknown (no existence leak — the
/// ledger-backed control tools carry the honest answer from the
/// durable record). The eviction itself is proven by
/// [`settled_activations_do_not_accumulate_without_bound`].
#[test]
fn the_bounded_settled_window_keeps_the_post_settle_answers_honest() {
    let (_sessions, manager, session) = rig();
    let parent = AgentId(uuid::Uuid::new_v4());
    let mut first = None;
    let mut last = None;
    for step in 0..70 {
        let mut one = request(&session, 0, Budget::default());
        one.parent = AgentId(parent.0);
        let outcome = manager
            .start(&one, &InstantChild { output: "x" })
            .expect("the delegation completes");
        if step == 0 {
            first = Some(outcome.activation.clone());
        }
        last = Some(outcome.activation);
    }
    let first = first.expect("the first activation");
    let last = last.expect("the last activation");

    // Inside the window: the owner's interrupt is the honest no-op.
    assert_eq!(
        manager.interrupt(&last, &parent),
        Ok(InterruptReport::AlreadySettled),
        "a recent settled activation reports the idempotent no-op"
    );
    let stranger = AgentId(uuid::Uuid::new_v4());
    assert_eq!(
        manager.interrupt(&last, &stranger),
        Err(InterruptRefused),
        "ownership is still enforced inside the window"
    );
    // Past the window: identical to unknown — no existence leak.
    assert_eq!(
        manager.interrupt(&first, &parent),
        Err(InterruptRefused),
        "an activation settled past the window denies like unknown"
    );
    assert_eq!(
        manager.interrupt(&ActivationId(uuid::Uuid::new_v4()), &parent),
        Err(InterruptRefused),
        "unknown denies identically"
    );
}
