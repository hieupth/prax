//! The registry core: agents, their sessions, idempotent command
//! admission.

use std::collections::{BTreeMap, BTreeSet};

use prax_contract::auth::PrincipalId;
use prax_contract::session::{AgentId, SessionHandle, SessionId, SessionStore};

/// The registry vocabulary is contract-owned (the agent-registry seam
/// carries the entry, the command, the admission verdict, and the
/// failure taxonomy); re-exported so existing paths keep working.
pub use prax_contract::session::{Admission, AdmittedCommand, AgentEntry, RegistryError};

/// The concrete registry behind the `prax/agent-registry` slot: creates
/// agents, hands out their sessions, and admits commands exactly once.
pub struct AgentRegistryService {
    session_core: std::sync::Arc<dyn SessionStore>,
    agents: std::sync::Mutex<Inner>,
}

struct Inner {
    agents: BTreeMap<String, AgentEntry>,
    admitted: BTreeSet<(String, String, String)>,
}

impl std::fmt::Debug for AgentRegistryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRegistryService")
            .finish_non_exhaustive()
    }
}

impl AgentRegistryService {
    /// Build over the session core (sessions are created through it).
    #[must_use]
    pub fn new(session_core: std::sync::Arc<dyn SessionStore>) -> Self {
        Self {
            session_core,
            agents: std::sync::Mutex::new(Inner {
                agents: BTreeMap::new(),
                admitted: BTreeSet::new(),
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

    /// Bind a NEW agent to an EXISTING durable session: the store must
    /// already know the session (it is opened, never minted), and the
    /// entry maps the agent to it — a reopened conversation's turns
    /// append THERE.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Session`] when the session is unknown to the
    /// store or the store refuses.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    pub fn create_for(
        &self,
        principal: PrincipalId,
        // The trait's symmetry with `create`; a bind mints no session,
        // so nothing here stamps it.
        _now: prax_contract::session::Timestamp,
        session: &SessionId,
    ) -> Result<AgentEntry, RegistryError> {
        // The session must exist: opening it is both the existence
        // check and the refusal shape (`UnknownSession` rides through
        // `RegistryError::Session`).
        let handle = self.session_core.open(session)?;
        let entry = AgentEntry {
            id: AgentId(uuid::Uuid::new_v4()),
            principal,
            session: handle.id(),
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
    /// `(principal, agent, command_id)` for the lifetime of this
    /// process: the exactly-once record is memory, not durable state,
    /// so a restart re-admits a retried id (durable admission is
    /// roadmap). A replay returns [`Admission::Duplicate`] and runs
    /// nothing — a reconnecting client never double-runs its command.
    /// Admission is a verdict only: driving the admitted command is the
    /// caller's job (the gateway turn loop), exactly as in production.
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
        let agent = command.agent.0.to_string();
        if !inner.agents.contains_key(&agent) {
            return Err(RegistryError::UnknownAgent);
        }
        let key = (command.principal.0, agent, command.command.0);
        if inner.admitted.insert(key) {
            Ok(Admission::Admitted)
        } else {
            Ok(Admission::Duplicate)
        }
    }
}

/// The same engine through the CONTRACT seam: the gateway creates
/// agents, reads their sessions, and admits commands through
/// `AgentRegistry` and never names this crate. Every method forwards to
/// its inherent sibling (inherent methods win name resolution, so the
/// forwarding cannot recurse).
impl prax_contract::session::AgentRegistry for AgentRegistryService {
    fn create(
        &self,
        principal: PrincipalId,
        now: prax_contract::session::Timestamp,
    ) -> Result<AgentEntry, RegistryError> {
        self.create(principal, now)
    }

    fn get(&self, agent: &AgentId) -> Result<AgentEntry, RegistryError> {
        self.get(agent)
    }

    /// The one registered agent whose session is `session` (the registry
    /// mints one session per agent, so at most one exists).
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] when no registered agent owns
    /// the session.
    ///
    /// # Panics
    ///
    /// Panics if the registry lock is poisoned.
    fn agent_for(&self, session: &SessionId) -> Result<AgentId, RegistryError> {
        let inner = self.agents.lock().expect("registry lock poisoned");
        inner
            .agents
            .values()
            .find(|entry| &entry.session == session)
            .map(|entry| entry.id.clone())
            .ok_or(RegistryError::UnknownAgent)
    }

    fn create_for(
        &self,
        principal: PrincipalId,
        now: prax_contract::session::Timestamp,
        session: &SessionId,
    ) -> Result<AgentEntry, RegistryError> {
        self.create_for(principal, now, session)
    }

    fn submit(&self, command: AdmittedCommand) -> Result<Admission, RegistryError> {
        self.submit(command)
    }
}
