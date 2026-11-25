//! The gateway's admission and post-turn maintenance over the CONTRACT
//! seams: a fake `AgentRegistry` and a fake `Compactor` — no registry or
//! compaction plugin type anywhere in this file — sit underneath the
//! real gateway state. An admission the fake registry refuses surfaces
//! exactly as the concrete registry's refusal does
//! (`GatewayError::UnknownAgent`), and a failing fake compactor produces
//! the durable compaction-failed note.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_contract::auth::{CommandId, PrincipalId};
use prax_contract::session::{
    Admission, AdmittedCommand, AgentEntry, AgentId, AgentRegistry, CompactionError, CompactionId,
    Compactor, RegistryError, SessionError, SessionEventData, SessionHandle, SessionId,
    SessionStore, Timestamp, TurnId,
};
use prax_contract::turn::{TurnDriver, TurnError, TurnEvent, TurnReport};
use prax_frontend_gateway::state::{GatewayError, GatewayState};
use prax_sessions::core::{InMemorySink, SessionCore};

/// A driver that settles every turn at once: the registry and compactor
/// seams are under test here, not the turn.
struct SettlingDriver;

impl TurnDriver for SettlingDriver {
    fn run_turn<'a>(
        &'a self,
        _agent: AgentId,
        _session: &'a SessionId,
        _user_text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
        Box::pin(async move {
            Ok(TurnReport {
                turn: TurnId(1),
                steps: 0,
                final_text: String::new(),
                hit_step_limit: false,
                usage: None,
            })
        })
    }

    fn run_turn_with_sink<'a>(
        &'a self,
        agent: AgentId,
        session: &'a SessionId,
        user_text: &'a str,
        _sink: &'a mut (dyn FnMut(TurnEvent) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<TurnReport, TurnError>> + Send + 'a>> {
        self.run_turn(agent, session, user_text)
    }

    fn resume<'a>(
        &'a self,
        _agent: AgentId,
        _session: &'a SessionId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<TurnReport>, TurnError>> + Send + 'a>> {
        Box::pin(async move { Ok(None) })
    }

    fn cancel_turn(&self, _agent: &AgentId) -> bool {
        false
    }
}

/// A fake registry: mints each agent's session through the store (the
/// gateway's spawned turn opens it) and deduplicates admissions in a
/// set — or, with `refuse_submissions`, refuses every command as an
/// unknown agent.
struct FakeRegistry {
    sessions: Arc<dyn SessionStore>,
    agents: Mutex<BTreeMap<uuid::Uuid, AgentEntry>>,
    admitted: Mutex<BTreeSet<String>>,
    refuse_submissions: bool,
}

impl AgentRegistry for FakeRegistry {
    fn create(&self, principal: PrincipalId, now: Timestamp) -> Result<AgentEntry, RegistryError> {
        let session = self.sessions.create(None, now)?;
        let entry = AgentEntry {
            id: AgentId(uuid::Uuid::new_v4()),
            principal,
            session: session.id(),
        };
        self.agents
            .lock()
            .expect("fake registry lock")
            .insert(entry.id.0, entry.clone());
        Ok(entry)
    }

    fn get(&self, agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        self.agents
            .lock()
            .expect("fake registry lock")
            .get(&agent.0)
            .cloned()
            .ok_or(RegistryError::UnknownAgent)
    }

    fn submit(&self, command: AdmittedCommand) -> Result<Admission, RegistryError> {
        self.get(&command.agent)?;
        if self.refuse_submissions {
            return Err(RegistryError::UnknownAgent);
        }
        if !self
            .admitted
            .lock()
            .expect("fake admitted lock")
            .insert(command.command.0)
        {
            return Ok(Admission::Duplicate);
        }
        Ok(Admission::Admitted)
    }
}

/// A fake compactor that wants every session compacted and then refuses
/// every boundary — the shape the gateway must name durably.
struct FailingCompactor;

impl Compactor for FailingCompactor {
    fn should_compact(&self, _session: &SessionHandle) -> bool {
        true
    }

    fn compact<'a>(
        &'a self,
        _session: &'a SessionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<CompactionId, CompactionError>> + Send + 'a>> {
        Box::pin(async move { Err(CompactionError::UnsafeBoundary) })
    }
}

/// A registry whose `create` refuses with a scripted error: a
/// session-store refusal (what the real registry returns when its store
/// fails) or an unknown-agent refusal.
struct RefusingCreate {
    refusal: RegistryError,
}

impl AgentRegistry for RefusingCreate {
    fn create(
        &self,
        _principal: PrincipalId,
        _now: Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        Err(self.refusal.clone())
    }

    fn get(&self, _agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    fn submit(&self, _command: AdmittedCommand) -> Result<Admission, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }
}

/// One store shared by the fake registry and the gateway state under
/// test, exactly as the composition root shares one store with the
/// registry plugin.
fn store() -> Arc<dyn SessionStore> {
    Arc::new(SessionCore::new(Arc::new(InMemorySink::new())))
}

/// What the fake registry does with a command.
#[derive(Clone, Copy)]
enum Posture {
    /// Deduplicate by command id and admit.
    Admit,
    /// Refuse every command as an unknown agent.
    Refuse,
}

fn fake_registry(sessions: &Arc<dyn SessionStore>, posture: Posture) -> Arc<FakeRegistry> {
    Arc::new(FakeRegistry {
        sessions: Arc::clone(sessions),
        agents: Mutex::new(BTreeMap::new()),
        admitted: Mutex::new(BTreeSet::new()),
        refuse_submissions: matches!(posture, Posture::Refuse),
    })
}

/// The fake registry is accepted by the gateway state as-is, and its
/// refusals surface exactly as the concrete registry's do: an unknown
/// agent, and an admission the registry refuses, are both
/// `GatewayError::UnknownAgent` — nothing else leaks through the seam.
#[tokio::test]
async fn a_fake_registry_refusal_surfaces_as_the_gateway_maps_it_today() {
    let sessions = store();
    let state = Arc::new(GatewayState::new(
        Arc::clone(&sessions),
        fake_registry(&sessions, Posture::Refuse),
        Arc::new(SettlingDriver),
        None,
    ));
    let agent = state.create_agent().expect("the fake mints an agent");
    assert!(
        matches!(
            state
                .submit_message(&agent, CommandId("cmd-1".to_owned()), "hello".to_owned())
                .expect_err("the fake refuses the admission"),
            GatewayError::UnknownAgent
        ),
        "a refused admission surfaces exactly as today"
    );
    let stranger = AgentId(uuid::Uuid::new_v4());
    assert!(
        matches!(
            state
                .submit_message(&stranger, CommandId("cmd-2".to_owned()), "hello".to_owned())
                .expect_err("an unknown agent is refused"),
            GatewayError::UnknownAgent
        ),
        "an unknown agent is refused the same way"
    );
    assert!(
        matches!(
            state
                .agent_session(&stranger)
                .expect_err("no session for a stranger"),
            GatewayError::UnknownAgent
        ),
        "the lookup refusal maps the same way"
    );
    let session = state.agent_session(&agent).expect("the agent's session");
    assert!(
        state.sessions.open(&session).is_ok(),
        "the fake minted the agent's session through the shared store"
    );
}

/// The fake compactor is accepted by the gateway state: after the turn
/// settles, the gateway asks the seam whether to compact, the fake
/// refuses, and the refusal lands as the durable compaction-failed note
/// — the same note the concrete engine's refusal produces — with no
/// turn-failed note beside it.
#[tokio::test]
async fn a_failing_fake_compactor_is_named_in_the_session() {
    let sessions = store();
    let mut state = GatewayState::new(
        Arc::clone(&sessions),
        fake_registry(&sessions, Posture::Admit),
        Arc::new(SettlingDriver),
        None,
    );
    state = state.with_compaction(Arc::new(FailingCompactor));
    let state = Arc::new(state);
    let agent = state.create_agent().expect("the fake mints an agent");
    let session = state.agent_session(&agent).expect("the agent's session");
    assert!(
        state
            .submit_message(
                &agent,
                CommandId("cmd-1".to_owned()),
                "compact me".to_owned()
            )
            .expect("the fake admits"),
        "the admission spawns the turn"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut note_seen = None;
    while tokio::time::Instant::now() < deadline {
        let events = state.sessions.open(&session).expect("opens").events(None);
        note_seen = events.iter().find_map(|event| match &event.data {
            SessionEventData::SystemMessage { message, .. }
                if message.contains("compaction failed") =>
            {
                Some(message.clone())
            }
            _ => None,
        });
        if note_seen.is_some() {
            assert!(
                !events.iter().any(|event| matches!(
                    &event.data,
                    SessionEventData::SystemMessage { message, .. }
                        if message.contains("turn failed")
                )),
                "the note is the compactor's, not a turn failure: {events:?}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let note = note_seen.expect("the fake compactor's refusal must be named in the session");
    assert_eq!(
        note,
        format!("compaction failed: {}", CompactionError::UnsafeBoundary),
        "the note carries the fake's refusal verbatim"
    );
}

/// The registry's refusal maps FAITHFULLY at agent creation: a
/// session-store refusal carries the store's own error
/// (`GatewayError::Session` — the wire's 503 class), it is not
/// swallowed into a 404 "unknown agent"; an unknown-agent refusal
/// stays `GatewayError::UnknownAgent`.
#[test]
fn agent_creation_maps_the_registry_refusal_faithfully() {
    let sessions = store();
    let store_refused = GatewayState::new(
        Arc::clone(&sessions),
        Arc::new(RefusingCreate {
            refusal: RegistryError::Session(SessionError::Persistence {
                detail: "disk refused".to_owned(),
            }),
        }),
        Arc::new(SettlingDriver),
        None,
    );
    let error = store_refused
        .create_agent()
        .expect_err("the store refusal must surface");
    assert!(
        matches!(
            &error,
            GatewayError::Session(SessionError::Persistence { detail })
                if detail == "disk refused"
        ),
        "a store refusal surfaces as the session error, verbatim — not a 404: {error:?}"
    );

    let unknown_refused = GatewayState::new(
        sessions,
        Arc::new(RefusingCreate {
            refusal: RegistryError::UnknownAgent,
        }),
        Arc::new(SettlingDriver),
        None,
    );
    assert!(
        matches!(
            unknown_refused.create_agent(),
            Err(GatewayError::UnknownAgent)
        ),
        "an unknown-agent refusal stays the unknown-agent error"
    );
}

/// A registry whose `get` refuses with a scripted error — the shape the
/// real registry returns when its session store fails mid-lookup. The
/// `agent_session` lookup, the `agent_busy` check, and the submit
/// admission's first step all sit on `get`.
struct RefusingGet {
    refusal: RegistryError,
}

impl AgentRegistry for RefusingGet {
    fn create(
        &self,
        _principal: PrincipalId,
        _now: Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    fn get(&self, _agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        Err(self.refusal.clone())
    }

    fn submit(&self, _command: AdmittedCommand) -> Result<Admission, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }
}

/// A registry whose `get` answers a fabricated entry and whose `submit`
/// refuses with a scripted error — the admission leg of
/// `submit_message`, reached only after the lookup succeeded.
struct RefusingSubmit {
    refusal: RegistryError,
}

impl AgentRegistry for RefusingSubmit {
    fn create(
        &self,
        _principal: PrincipalId,
        _now: Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    fn get(&self, agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        Ok(AgentEntry {
            id: agent.clone(),
            principal: PrincipalId("operator".to_owned()),
            session: SessionId(uuid::Uuid::new_v4()),
        })
    }

    fn submit(&self, _command: AdmittedCommand) -> Result<Admission, RegistryError> {
        Err(self.refusal.clone())
    }
}

/// The sibling registry interactions — the submit lookup, the submit
/// admission, `agent_session`, and `agent_busy` — map the registry's
/// refusal FAITHFULLY, exactly as creation does: a session-store
/// refusal carries the store's own error (`GatewayError::Session`, the
/// wire's 503 class), it is not swallowed into a 404 "unknown agent";
/// an unknown-agent refusal stays `GatewayError::UnknownAgent`.
#[test]
fn sibling_registry_refusals_map_faithfully() {
    let stranger = AgentId(uuid::Uuid::new_v4());
    let command = || CommandId("cmd-1".to_owned());
    let store_refusal = || {
        RegistryError::Session(SessionError::Persistence {
            detail: "disk refused".to_owned(),
        })
    };
    let carries_the_store_error = |error: GatewayError, what: &str| {
        assert!(
            matches!(
                &error,
                GatewayError::Session(SessionError::Persistence { detail })
                    if detail == "disk refused"
            ),
            "{what} surfaces as the session error, verbatim — not a 404: {error:?}"
        );
    };

    // The lookup leg (`get`).
    let refused_lookup = Arc::new(GatewayState::new(
        store(),
        Arc::new(RefusingGet {
            refusal: store_refusal(),
        }),
        Arc::new(SettlingDriver),
        None,
    ));
    carries_the_store_error(
        refused_lookup
            .agent_session(&stranger)
            .expect_err("the lookup's store refusal must surface"),
        "the agent_session lookup",
    );
    carries_the_store_error(
        refused_lookup
            .agent_busy(&stranger)
            .expect_err("the busy-check's store refusal must surface"),
        "the agent_busy check",
    );
    carries_the_store_error(
        refused_lookup
            .submit_message(&stranger, command(), "hello".to_owned())
            .expect_err("the submit lookup's store refusal must surface"),
        "the submit lookup",
    );

    // The admission leg (`submit`), reached after the lookup succeeded.
    let refused_admission = Arc::new(GatewayState::new(
        store(),
        Arc::new(RefusingSubmit {
            refusal: store_refusal(),
        }),
        Arc::new(SettlingDriver),
        None,
    ));
    carries_the_store_error(
        refused_admission
            .submit_message(&stranger, command(), "hello".to_owned())
            .expect_err("the admission's store refusal must surface"),
        "the submit admission",
    );

    // The control: an unknown-agent refusal stays the unknown-agent
    // error at every leg.
    let unknown_lookup = GatewayState::new(
        store(),
        Arc::new(RefusingGet {
            refusal: RegistryError::UnknownAgent,
        }),
        Arc::new(SettlingDriver),
        None,
    );
    assert!(matches!(
        unknown_lookup.agent_session(&stranger),
        Err(GatewayError::UnknownAgent)
    ));
    assert!(matches!(
        unknown_lookup.agent_busy(&stranger),
        Err(GatewayError::UnknownAgent)
    ));
    let unknown_admission = Arc::new(GatewayState::new(
        store(),
        Arc::new(RefusingSubmit {
            refusal: RegistryError::UnknownAgent,
        }),
        Arc::new(SettlingDriver),
        None,
    ));
    assert!(matches!(
        unknown_admission.submit_message(&stranger, command(), "hello".to_owned()),
        Err(GatewayError::UnknownAgent)
    ));
}
