//! Control tools: ledger-based status, MANAGER-decided interrupt
//! ownership, restart idempotency.

use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::orchestration::{ActivationId, SubagentStop};
use prax_contract::session::{AgentId, SessionEventData, SessionId, SessionStore, SubagentEvent};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::ToolOutcome;
use prax_orchestration::manager::SubagentManagerService;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_tool_subagent_control::{ControlBoard, InterruptTool, ListTool};

/// A real manager over `sessions` — the concrete type is a test fixture;
/// production resolves the contract `SubagentInterrupt` seam.
fn manager_over(sessions: &Arc<dyn SessionStore>) -> Arc<SubagentManagerService> {
    Arc::new(SubagentManagerService::new(Arc::clone(sessions)))
}

/// One activation, live in `session`'s durable ledger.
fn activate_in(sessions: &Arc<dyn SessionStore>, session: &SessionId) -> ActivationId {
    let activation = ActivationId(uuid::Uuid::new_v4());
    sessions
        .open(session)
        .expect("opens")
        .append(
            vec![SessionEventData::Subagent(SubagentEvent::Activated {
                activation: ActivationId(activation.0),
                parent: AgentId(uuid::Uuid::new_v4()),
                child: (
                    AgentId(uuid::Uuid::new_v4()),
                    SessionId(uuid::Uuid::new_v4()),
                ),
            })],
            now_millis(),
        )
        .expect("appends");
    activation
}

/// The model-visible text a settled outcome carries (both success and
/// failure).
fn model_text(outcome: &ToolOutcome) -> String {
    let content = match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content,
        other => panic!("expected a settled outcome, got {other:?}"),
    };
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under a throwaway agent and token.
fn ctx_for(session: &SessionId) -> prax_contract::tool::ToolContext {
    prax_contract::tool::ToolContext {
        session: SessionId(session.0),
        agent: AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

#[test]
fn list_reads_settled_flags_from_the_durable_ledger() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let board = ControlBoard::new(Arc::clone(&sessions));

    let a1 = ActivationId(uuid::Uuid::new_v4());
    let a2 = ActivationId(uuid::Uuid::new_v4());
    let handle = sessions.open(&session).expect("opens");
    handle
        .append(
            vec![
                SessionEventData::Subagent(SubagentEvent::Activated {
                    activation: ActivationId(a1.0),
                    parent: AgentId(uuid::Uuid::new_v4()),
                    child: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                }),
                SessionEventData::Subagent(SubagentEvent::Activated {
                    activation: ActivationId(a2.0),
                    parent: AgentId(uuid::Uuid::new_v4()),
                    child: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                }),
                SessionEventData::Subagent(SubagentEvent::Settled {
                    activation: ActivationId(a1.0),
                    stop: SubagentStop::Completed,
                }),
            ],
            now_millis(),
        )
        .expect("appends");

    let statuses = board.list(&session).expect("lists");
    assert_eq!(statuses.len(), 2);
    assert!(statuses.iter().any(|s| s.activation.0 == a1.0 && s.settled));
    assert!(
        statuses
            .iter()
            .any(|s| s.activation.0 == a2.0 && !s.settled)
    );
}

#[test]
fn list_schema_declares_no_arguments() {
    let board = ControlBoard::new(Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    let definition = ListTool::new(Arc::new(board)).definition();
    assert_eq!(definition.name.name, "list");
    let properties = definition
        .parameters
        .get("properties")
        .and_then(|value| value.as_object())
        .expect("an object schema with properties");
    assert!(
        properties.is_empty(),
        "`subagent.list` reads no arguments, so none may be advertised: {properties:?}"
    );
}

#[test]
fn interrupt_schema_requires_the_activation_it_reads() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let board = ControlBoard::new(Arc::clone(&sessions));
    let definition = InterruptTool::new(Arc::new(board), manager_over(&sessions)).definition();
    assert_eq!(definition.name.name, "interrupt");
    let properties = definition
        .parameters
        .get("properties")
        .and_then(|value| value.as_object())
        .expect("an object schema with properties");
    assert!(
        properties.contains_key("activation"),
        "the invoke reads `activation`, so the schema declares it: {properties:?}"
    );
    assert_eq!(
        definition
            .parameters
            .get("required")
            .and_then(|value| value.as_array())
            .map(std::vec::Vec::len),
        Some(1),
        "`activation` is mandatory: {definition:?}"
    );
}

#[test]
fn interrupt_of_a_settled_activation_is_a_noop_success() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &session);
    sessions
        .open(&session)
        .expect("opens")
        .append(
            vec![SessionEventData::Subagent(SubagentEvent::Settled {
                activation: ActivationId(activation.0),
                stop: SubagentStop::Completed,
            })],
            now_millis(),
        )
        .expect("appends");

    // A RESTARTED manager tracks nothing; the caller's own ledger still
    // answers the idempotent no-op.
    let tool = InterruptTool::new(
        Arc::new(ControlBoard::new(Arc::clone(&sessions))),
        manager_over(&sessions),
    );
    let arguments = serde_json::json!({ "activation": activation.0.to_string() });
    let settled = tool
        .invoke_with_session(&ctx_for(&session), &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(settled, ToolOutcome::Succeeded { .. }),
        "interrupting a settled activation is a no-op, never an error: {settled:?}"
    );
    assert!(
        model_text(&settled).contains("already settled"),
        "the no-op says so, it does not claim an interrupt was delivered: {}",
        model_text(&settled)
    );
}

/// A live-in-the-ledger activation the manager does not track (a
/// restart orphan) denies: its token is gone and nothing can be
/// delivered — refusing does not settle it, and the refusal is the
/// same one a foreign caller gets.
#[test]
fn interrupt_of_a_live_but_untracked_activation_denies() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &session);
    let tool = InterruptTool::new(
        Arc::new(ControlBoard::new(Arc::clone(&sessions))),
        manager_over(&sessions),
    );
    let arguments = serde_json::json!({ "activation": activation.0.to_string() });
    let outcome = tool
        .invoke_with_session(&ctx_for(&session), &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Forbidden { .. },
                ..
            }
        ),
        "a live activation with no manager token is not interruptable: {outcome:?}"
    );
    assert_eq!(
        sessions.open(&session).expect("opens").events(None).len(),
        1,
        "the denial writes nothing to the ledger"
    );
}

#[test]
fn interrupt_without_a_session_refuses_instead_of_fabricating_ownership() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let activation = activate_in(&sessions, &session);
    let tool = InterruptTool::new(
        Arc::new(ControlBoard::new(Arc::clone(&sessions))),
        manager_over(&sessions),
    );
    let outcome = tool.invoke(serde_json::json!({ "activation": activation.0.to_string() }));
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                ..
            }
        ),
        "no session context means no ownership check at all, not a fabricated one: {outcome:?}"
    );
}

// ---------------------------------------------------------------------------
// The interrupt tool through the REAL manager: the tool's interrupt
// actually cancels the manager activation, and ownership denials come
// from the manager (single source of truth), never re-derived here.
// ---------------------------------------------------------------------------

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use prax_contract::tool::CancellationToken;
use prax_orchestration::manager::{ActivationRequest, Budget, ChildOutcome};
use prax_orchestration::subagents::ChildExecutor;

/// A child that parks inside `run` until the gate opens and races back
/// with its natural stop, ignoring any token flip (an oblivious child).
struct ParkedChild {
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

impl ChildExecutor for ParkedChild {
    fn run(
        &self,
        job: prax_orchestration::manager::ActivationJob,
    ) -> prax_orchestration::manager::ChildOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.gate.wait();
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: "child finished".to_owned(),
        }
    }
}

/// The activation id the manager ledgered before the child ran.
fn live_activation_of(sessions: &Arc<dyn SessionStore>, session: &SessionId) -> ActivationId {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .iter()
        .find_map(|event| match &event.data {
            prax_contract::session::SessionEventData::Subagent(
                prax_contract::session::SubagentEvent::Activated { activation, .. },
            ) => Some(ActivationId(activation.0)),
            _ => None,
        })
        .expect("the activation is ledgered before the child runs")
}

/// One settled activation outcome, delivered from the parked worker.
type ParkedOutcome =
    Result<prax_orchestration::manager::ChildOutcome, prax_orchestration::manager::SubagentError>;

/// Park one manager `start` on a worker thread so the tool can
/// interrupt while the activation is live.
fn start_parked(
    manager: &Arc<SubagentManagerService>,
    request: ActivationRequest,
    executor: Arc<dyn ChildExecutor>,
) -> std::sync::mpsc::Receiver<ParkedOutcome> {
    let manager = Arc::clone(manager);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(manager.start(&request, executor.as_ref()));
    });
    rx
}

/// The parked rig: a live manager activation owned by `owner` in
/// `owner`'s session, its child parked inside the executor.
struct ParkedRig {
    sessions: Arc<dyn SessionStore>,
    manager: Arc<SubagentManagerService>,
    session: SessionId,
    owner: AgentId,
    activation: ActivationId,
    gate: Arc<Gate>,
    outcomes: std::sync::mpsc::Receiver<ParkedOutcome>,
}

fn parked_rig() -> ParkedRig {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let owner = AgentId(uuid::Uuid::new_v4());
    let gate = Arc::new(Gate::shut());
    let entered = Arc::new(AtomicUsize::new(0));
    let executor: Arc<dyn ChildExecutor> = Arc::new(ParkedChild {
        gate: Arc::clone(&gate),
        entered: Arc::clone(&entered),
    });
    let outcomes = start_parked(
        &manager,
        ActivationRequest {
            parent: AgentId(owner.0),
            parent_session: SessionId(session.0),
            task: "a long task".to_owned(),
            depth: 0,
            budget: Budget::default(),
            route: None,
            allowed_tools: None,
        },
        executor,
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never entered its executor"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let activation = live_activation_of(&sessions, &session);
    ParkedRig {
        sessions,
        manager,
        session,
        owner,
        activation,
        gate,
        outcomes,
    }
}

#[test]
fn interrupt_via_the_tool_actually_cancels_the_manager_activation() {
    let rig = parked_rig();
    let board = ControlBoard::new(Arc::clone(&rig.sessions));
    let tool = InterruptTool::new(Arc::new(board), rig.manager);
    let ctx = prax_contract::tool::ToolContext {
        session: SessionId(rig.session.0),
        agent: AgentId(rig.owner.0),
        cancellation: CancellationToken::new(),
    };
    let arguments = serde_json::json!({ "activation": rig.activation.0.to_string() });
    let outcome = tool
        .invoke_with_session(&ctx, &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "the owner may interrupt a live child: {outcome:?}"
    );

    rig.gate.release();
    let child = rig
        .outcomes
        .recv_timeout(Duration::from_secs(5))
        .expect("the child settles after the gate opens")
        .expect("the activation completes");
    assert_eq!(
        child.stop,
        SubagentStop::Interrupted,
        "the tool's interrupt must flip the manager's token, not merely claim to"
    );
    // The durable ledger records the interrupt, not the natural stop.
    let settled = rig.sessions.open(&rig.session).expect("opens").events(None);
    assert!(matches!(
        &settled[1].data,
        prax_contract::session::SessionEventData::Subagent(
            prax_contract::session::SubagentEvent::Settled { stop, .. }
        ) if *stop == SubagentStop::Interrupted
    ));
}

#[test]
fn foreign_tool_interrupt_denies_like_the_manager() {
    let rig = parked_rig();
    let board = ControlBoard::new(Arc::clone(&rig.sessions));
    let seam: Arc<dyn prax_contract::orchestration::SubagentInterrupt> = {
        let concrete: Arc<SubagentManagerService> = Arc::clone(&rig.manager);
        concrete
    };
    let tool = InterruptTool::new(Arc::new(board), seam);
    let arguments = serde_json::json!({ "activation": rig.activation.0.to_string() });

    // A stranger agent IN THE OWNER'S SESSION: ownership must come from
    // the manager's agent binding, not from session reachability.
    let stranger = prax_contract::tool::ToolContext {
        session: SessionId(rig.session.0),
        agent: AgentId(uuid::Uuid::new_v4()),
        cancellation: CancellationToken::new(),
    };
    let foreign = tool
        .invoke_with_session(&stranger, &arguments)
        .expect("session-aware execution");
    assert!(
        matches!(
            foreign,
            ToolOutcome::Failed {
                error: Error::Forbidden { .. },
                ..
            }
        ),
        "the manager's denial surfaces as the tool's denial: {foreign:?}"
    );

    // An unknown id denies identically — no existence leak.
    let unknown_arguments = serde_json::json!({ "activation": uuid::Uuid::new_v4().to_string() });
    let unknown = tool
        .invoke_with_session(&stranger, &unknown_arguments)
        .expect("session-aware execution");
    assert_eq!(
        model_text(&foreign),
        model_text(&unknown),
        "foreign and unknown deny identically"
    );
    assert!(
        !rig.manager.is_settled(&rig.activation),
        "a denied interrupt settles nothing"
    );

    rig.gate.release();
    let _ = rig.outcomes.recv_timeout(Duration::from_secs(5));
}
