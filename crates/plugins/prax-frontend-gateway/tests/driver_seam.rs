//! The gateway's turn path over the CONTRACT driver seam: a scripted
//! fake `TurnDriver` — no agent-loop type anywhere in this file —
//! receives the gateway's run / resume / cancel calls. The gateway's
//! crashed-turn self-heal reads the contract error, so a second driver
//! implementation can serve the gateway without touching it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_agent_registry::registry::AgentRegistryService;
use prax_contract::auth::CommandId;
use prax_contract::session::SessionStore;
use prax_contract::session::{AgentId, SessionId, TurnId};
use prax_contract::turn::{TurnDriver, TurnError, TurnEvent, TurnReport};
use prax_frontend_gateway::state::GatewayState;
use prax_sessions::core::{InMemorySink, SessionCore};

/// One call the fake driver observed, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Run { session: SessionId, text: String },
    Resume { session: SessionId },
    Cancel { agent: AgentId },
}

/// A scripted driver answering from its call log: a session's FIRST run
/// refuses with `TurnError::TurnOpen` (the crashed-predecessor shape the
/// gateway self-heals), its resume repairs, and every later run settles.
struct ScriptedDriver {
    calls: Mutex<Vec<Call>>,
    /// Sessions whose next run refuses as open.
    open: Mutex<Vec<SessionId>>,
}

impl ScriptedDriver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            open: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, Vec<Call>> {
        self.calls.lock().expect("call log lock")
    }

    fn run(&self, session: &SessionId, text: &str) -> Result<TurnReport, TurnError> {
        self.calls().push(Call::Run {
            session: session.clone(),
            text: text.to_owned(),
        });
        let refused = self
            .open
            .lock()
            .expect("open-session lock")
            .contains(session);
        if refused {
            return Err(TurnError::TurnOpen { turn: TurnId(1) });
        }
        Ok(TurnReport {
            turn: TurnId(2),
            steps: 1,
            final_text: format!("answered: {text}"),
            hit_step_limit: false,
            usage: None,
        })
    }
}

impl TurnDriver for ScriptedDriver {
    fn run_turn<'a>(
        &'a self,
        _agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TurnReport, TurnError>> + Send + 'a>,
    > {
        Box::pin(async move { self.run(session, user_text) })
    }

    fn run_turn_with_sink<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
        _sink: &'a mut (dyn FnMut(TurnEvent) + Send),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<TurnReport, TurnError>> + Send + 'a>,
    > {
        self.run_turn(agent, session, user_text)
    }

    fn resume<'a>(
        &'a self,
        _agent: AgentId,
        session: &'a SessionId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<TurnReport>, TurnError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.calls().push(Call::Resume {
                session: session.clone(),
            });
            self.open
                .lock()
                .expect("open-session lock")
                .retain(|open| open != session);
            Ok(None)
        })
    }

    fn cancel_turn(&self, agent: &AgentId) -> bool {
        self.calls().push(Call::Cancel {
            agent: agent.clone(),
        });
        true
    }
}

/// Everything the gateway does to a driver crosses the contract seam,
/// in order: the first run refuses as open, the gateway resumes, runs
/// the message again as its own turn, and a later cancel reaches the
/// same fake. Red on the pre-seam gateway by construction — its state
/// could only be built over the concrete `ReactDriver`.
#[tokio::test]
async fn the_gateway_drives_turns_through_the_contract_driver() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let agents = Arc::new(AgentRegistryService::new(Arc::clone(&sessions)));
    let driver = ScriptedDriver::new();
    // Typed on purpose: the concrete fake meets the seam's trait object
    // at the call, not inside `Arc::clone`'s own inference.
    let typed: Arc<ScriptedDriver> = Arc::clone(&driver);
    let state = Arc::new(GatewayState::new(sessions, agents, typed, None));
    let agent = state.create_agent().expect("agent mints");
    let session = state.agent_session(&agent).expect("the agent's session");
    driver
        .open
        .lock()
        .expect("open-session lock")
        .push(session.clone());

    assert!(
        state
            .submit_message(&agent, CommandId("cmd-seam".to_owned()), "hello".to_owned(),)
            .expect("the message is admitted"),
        "a first command admits"
    );
    // The turn runs as a spawned task: wait for the self-heal to finish
    // crossing the seam (run → resume → run).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while driver.calls().len() < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the spawned turn never reached the driver: {:?}",
            driver.calls()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        state.cancel_turn(&agent).expect("cancel answers"),
        "the fake's cancel answers true through the gateway"
    );
    assert_eq!(
        *driver.calls(),
        vec![
            Call::Run {
                session: session.clone(),
                text: "hello".to_owned(),
            },
            Call::Resume {
                session: session.clone(),
            },
            Call::Run {
                session: session.clone(),
                text: "hello".to_owned(),
            },
            Call::Cancel { agent },
        ],
        "run → resume → run → cancel, each as the gateway made it"
    );
}
