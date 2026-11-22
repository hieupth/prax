//! The manager core: activations, budgets, lineage, one terminal.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use prax_contract::orchestration::ActivationId;
use prax_contract::session::{AgentId, SessionEventData, SessionId, SubagentEvent, Timestamp};
use prax_sessions::core::{SessionCore, SessionError, now_millis};

/// What a child may spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Maximum `ReAct` steps the child may take.
    pub max_steps: u32,
    /// Maximum concurrent live siblings per parent.
    pub max_concurrent: u32,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_steps: 16,
            max_concurrent: 4,
        }
    }
}

/// One activation request.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivationRequest {
    /// Who is delegating.
    pub parent: AgentId,
    /// The parent's session (ledger target).
    pub parent_session: SessionId,
    /// The task, as the model stated it.
    pub task: String,
    /// The delegation depth (root agent = 0).
    pub depth: u32,
    /// The budget.
    pub budget: Budget,
}

/// Everything the child executor needs to run one activation.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivationJob {
    /// The request that started it.
    pub request: ActivationRequest,
    /// The stable activation identity.
    pub activation: ActivationId,
    /// The freshly minted child agent.
    pub child: AgentId,
    /// The child's own session log.
    pub child_session: SessionId,
}

/// A live activation as the parent tool sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivationHandle {
    /// Stable activation identity.
    pub activation: ActivationId,
    /// The child's own agent.
    pub child: AgentId,
    /// The child's own session log.
    pub child_session: SessionId,
}

/// The child's terminal outcome (exactly one per activation).
#[derive(Debug, Clone, PartialEq)]
pub struct ChildOutcome {
    /// Which activation settled.
    pub activation: ActivationId,
    /// The terminal state.
    pub stop: prax_contract::orchestration::SubagentStop,
    /// The child's final text output.
    pub output: String,
}

/// Manager failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SubagentError {
    /// The session store refused the ledger append.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
    /// The parent's concurrency budget is exhausted.
    #[error("concurrency cap reached: {allowed} live children max")]
    ConcurrencyCap {
        /// The configured cap.
        allowed: u32,
    },
    /// The depth ceiling was hit (runaway delegation).
    #[error("depth ceiling reached at {depth}")]
    DepthCeiling {
        /// The depth that was refused.
        depth: u32,
    },
    /// The activation does not exist or already settled.
    #[error("unknown or already-settled activation")]
    UnknownActivation,
}

/// The maximum delegation depth, period.
#[must_use]
pub fn max_depth() -> u32 {
    3
}

/// The `prax/subagent-manager` service.
pub struct SubagentManagerService {
    sessions: Arc<SessionCore>,
    inner: Mutex<BTreeMap<String, LiveActivation>>,
}

#[derive(Debug, Clone)]
struct LiveActivation {
    parent: AgentId,
    parent_session: SessionId,
    settled: bool,
}

impl std::fmt::Debug for SubagentManagerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentManagerService")
            .finish_non_exhaustive()
    }
}

impl SubagentManagerService {
    /// Build over the session store (the parent's ledger).
    #[must_use]
    pub fn new(sessions: Arc<SessionCore>) -> Self {
        Self {
            sessions,
            inner: Mutex::new(BTreeMap::new()),
        }
    }

    /// Open an activation: validate budget + depth, reserve the parent's
    /// concurrency slot (check and reservation are ONE atomic decision),
    /// ledger the intent (subagent/activated in the PARENT's log —
    /// durable before the child starts), then hand the job to the
    /// executor and settle its single terminal (subagent/settled).
    ///
    /// # Errors
    ///
    /// [`SubagentError::ConcurrencyCap`] / [`SubagentError::DepthCeiling`]
    /// refuse before anything is ledgered; [`SubagentError::Session`] if
    /// an append is refused (the reservation is rolled back, so a
    /// refused write never consumes the parent's budget).
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    pub fn start(
        &self,
        request: &ActivationRequest,
        executor: &dyn crate::subagents::ChildExecutor,
    ) -> Result<ChildOutcome, SubagentError> {
        if request.depth >= max_depth() {
            return Err(SubagentError::DepthCeiling {
                depth: request.depth,
            });
        }

        // Durable intent in the PARENT's log before the child exists.
        let job = ActivationJob {
            activation: ActivationId(uuid::Uuid::new_v4()),
            child: AgentId(uuid::Uuid::new_v4()),
            child_session: SessionId(uuid::Uuid::new_v4()),
            request: request.clone(),
        };

        // Check the cap and take the slot in ONE lock scope: racing
        // starts must not both pass a count that predates either
        // reservation.
        {
            let mut inner = self.inner.lock().expect("subagent lock poisoned");
            let live_for_parent = inner
                .values()
                .filter(|live| !live.settled && live.parent == request.parent)
                .count();
            let allowed = usize::try_from(request.budget.max_concurrent).unwrap_or(usize::MAX);
            if live_for_parent >= allowed {
                return Err(SubagentError::ConcurrencyCap {
                    allowed: request.budget.max_concurrent,
                });
            }
            inner.insert(
                job.activation.0.to_string(),
                LiveActivation {
                    parent: AgentId(request.parent.0),
                    parent_session: SessionId(request.parent_session.0),
                    settled: false,
                },
            );
        }

        // The slot is reserved; if the durable write is refused, give it
        // back — an unledgered activation must not haunt the budget.
        if let Err(error) = self.sessions.open(&request.parent_session)?.append(
            vec![SessionEventData::Subagent(SubagentEvent::Activated {
                activation: ActivationId(job.activation.0),
                parent: AgentId(request.parent.0),
                child: (AgentId(job.child.0), SessionId(job.child_session.0)),
            })],
            now_millis(),
        ) {
            self.inner
                .lock()
                .expect("subagent lock poisoned")
                .remove(&job.activation.0.to_string());
            return Err(SubagentError::Session(error));
        }

        // Execute to exactly one terminal.
        let outcome = executor.run(job);
        self.settle(outcome, now_millis())
    }

    /// Settle one activation: exactly-once, ledgered in the parent's
    /// log (subagent/settled).
    ///
    /// # Errors
    ///
    /// [`SubagentError::UnknownActivation`] for unknown/double settles;
    /// [`SubagentError::Session`] if the append is refused.
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    pub fn settle(
        &self,
        outcome: ChildOutcome,
        now: Timestamp,
    ) -> Result<ChildOutcome, SubagentError> {
        let key = outcome.activation.0.to_string();
        let parent_session = {
            let mut inner = self.inner.lock().expect("subagent lock poisoned");
            let Some(live) = inner.get_mut(&key) else {
                return Err(SubagentError::UnknownActivation);
            };
            if live.settled {
                return Err(SubagentError::UnknownActivation);
            }
            live.settled = true;
            SessionId(live.parent_session.0)
        };
        self.sessions.open(&parent_session)?.append(
            vec![SessionEventData::Subagent(SubagentEvent::Settled {
                activation: ActivationId(outcome.activation.0),
                stop: outcome.stop,
            })],
            now,
        )?;
        Ok(outcome)
    }

    /// How many of this parent's activations are live right now.
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    #[must_use]
    pub fn live_count(&self, parent: &AgentId) -> usize {
        self.inner
            .lock()
            .expect("subagent lock poisoned")
            .values()
            .filter(|live| !live.settled && &live.parent == parent)
            .count()
    }

    /// Whether an activation already settled (exactly-once check).
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    #[must_use]
    pub fn is_settled(&self, activation: &ActivationId) -> bool {
        self.inner
            .lock()
            .expect("subagent lock poisoned")
            .get(&activation.0.to_string())
            .is_some_and(LiveActivation::settled_flag)
    }
}

impl LiveActivation {
    fn settled_flag(live: &Self) -> bool {
        live.settled
    }
}
