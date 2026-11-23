//! The registry core: agents, their sessions, idempotent command
//! admission.

use std::collections::{BTreeMap, BTreeSet};

use prax_contract::auth::PrincipalId;
use prax_contract::session::{AgentId, SessionHandle, SessionStore};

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
    inbox: Vec<AdmittedCommand>,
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

    fn session(&self, agent: &AgentId) -> Result<SessionHandle, RegistryError> {
        self.session(agent)
    }

    fn submit(&self, command: AdmittedCommand) -> Result<Admission, RegistryError> {
        self.submit(command)
    }
}
