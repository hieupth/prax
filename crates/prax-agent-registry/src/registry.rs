//! The registry core: agents, their sessions, idempotent command
//! admission.

use std::collections::{BTreeMap, BTreeSet};

use prax_contract::auth::{CommandId, PrincipalId};
use prax_contract::session::{AgentId, SessionId};
use prax_sessions::core::{SessionCore, SessionError, SessionHandle};

/// Failure of a registry operation.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// No agent exists under this id.
    #[error("unknown agent")]
    UnknownAgent,
    /// The session store refused a session operation.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
}

/// One live agent: its identity, its session, and its inbox state.
#[derive(Debug, Clone)]
pub struct AgentEntry {
    /// The agent identity.
    pub id: AgentId,
    /// Who owns this agent.
    pub principal: PrincipalId,
    /// The agent's canonical session.
    pub session: SessionId,
}

/// An admitted command, deduplicated by `(principal, agent, command_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedCommand {
    /// Who submitted it.
    pub principal: PrincipalId,
    /// Which agent it targets.
    pub agent: AgentId,
    /// The caller's idempotency key.
    pub command: CommandId,
}

/// What a submission returned.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admission {
    /// First time this command id was seen: it is queued.
    Admitted,
    /// Seen before (a reconnect replay, a client retry): nothing queued,
    /// nothing failed — the original admission still stands.
    Duplicate,
}

/// The agent registry service (`prax/agent-registry`): creates agents,
/// hands out their sessions, and admits commands exactly once.
pub struct AgentRegistryService {
    session_core: std::sync::Arc<SessionCore>,
    agents: std::sync::Mutex<Inner>,
}

struct Inner {
    agents: BTreeMap<String, AgentEntry>,
    admitted: BTreeSet<(String, String, String)>,
    inbox: Vec<AdmittedCommand>,
}

impl std::fmt::Debug for AgentRegistryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRegistryService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for AgentRegistryService {
    const NAME: &'static str =
        <prax_contract::service::AgentRegistry as cordis_core::Service>::NAME;
}

impl AgentRegistryService {
    /// Build over the session core (sessions are created through it).
    #[must_use]
    pub fn new(session_core: std::sync::Arc<SessionCore>) -> Self {
        Self {
            session_core,
            agents: std::sync::Mutex::new(Inner {
                agents: BTreeMap::new(),
                admitted: BTreeSet::new(),
                inbox: Vec::new(),
            }),
        }
    }

    /// Create an agent with its own fresh session.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Session`] when the session store refuses.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn create(
        &self,
        principal: PrincipalId,
        now: prax_contract::session::Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        let session = self.session_core.create(None, now)?;
        let entry = AgentEntry {
            id: AgentId(uuid::Uuid::new_v4()),
            principal,
            session: session.id(),
        };
        self.agents
            .lock()
            .expect("registry lock poisoned")
            .agents
            .insert(entry.id.0.to_string(), entry.clone());
        Ok(entry)
    }

    /// Look one agent up.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] when the id is not registered.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn get(&self, agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        self.agents
            .lock()
            .expect("registry lock poisoned")
            .agents
            .get(&agent.0.to_string())
            .cloned()
            .ok_or(RegistryError::UnknownAgent)
    }

    /// The agent's live session handle (the sole way to write its log).
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] for an unknown agent, or the
    /// session store's error when the session must be restored.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn session(&self, agent: &AgentId) -> Result<SessionHandle, RegistryError> {
        let entry = self.get(agent)?;
        Ok(self.session_core.open(&entry.session)?)
    }

    /// Admit a command, at most once per
    /// `(principal, agent, command_id)`. A replay returns
    /// [`Admission::Duplicate`] and queues nothing — a reconnecting
    /// client never double-runs its command.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] for an unknown agent.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn submit(&self, command: AdmittedCommand) -> Result<Admission, RegistryError> {
        let mut inner = self.agents.lock().expect("registry lock poisoned");
        if !inner.agents.contains_key(&command.agent.0.to_string()) {
            return Err(RegistryError::UnknownAgent);
        }
        let key = (
            command.principal.0.clone(),
            command.agent.0.to_string(),
            command.command.0.clone(),
        );
        if !inner.admitted.insert(key) {
            return Ok(Admission::Duplicate);
        }
        inner.inbox.push(command);
        Ok(Admission::Admitted)
    }

    /// Drain queued commands (the agent loop's inbox pump), oldest first.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    #[must_use]
    pub fn drain_inbox(&self) -> Vec<AdmittedCommand> {
        std::mem::take(&mut self.agents.lock().expect("registry lock poisoned").inbox)
    }

    /// How many commands wait in the inbox.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    #[must_use]
    pub fn inbox_len(&self) -> usize {
        self.agents
            .lock()
            .expect("registry lock poisoned")
            .inbox
            .len()
    }
}
