//! The manager core: activations, budgets, lineage, one terminal, and
//! a bounded settled window.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use prax_contract::orchestration::{
    ActivationId, InterruptRefused, SubagentInterrupt, SubagentStop,
};
use prax_contract::session::{
    AgentId, SessionEventData, SessionId, SessionStore, SubagentEvent, Timestamp,
};
use prax_contract::session::{SessionError, now_millis};
use prax_contract::tool::CancellationToken;

/// What a child may spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Maximum `ReAct` steps the child may take. Enforced at admission:
    /// a delegation whose budget grants no steps is refused, never
    /// admitted to burn the parent's slot. The in-turn step ceiling
    /// stays the driver's own until the runner seam carries budgets.
    pub max_steps: u32,
    /// Maximum concurrent live siblings per parent (enforced atomically
    /// with the slot reservation).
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
    /// The model route the child turn runs on; `None` keeps the
    /// runner's own route.
    pub route: Option<prax_contract::llm::ModelRoute>,
    /// The model-facing tool names the child may call; `None`
    /// restricts nothing.
    pub allowed_tools: Option<Vec<String>>,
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
    /// The activation's cancellation token, minted fresh per activation.
    /// [`SubagentManagerService::interrupt`] flips it; the settle path
    /// records the interrupt for a flipped token (executors observe it
    /// at entry today — mid-turn observation lands with RT-4).
    pub cancellation: CancellationToken,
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
    pub stop: SubagentStop,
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
    /// The activation does not exist, is not the caller's, or already
    /// settled — the refusals are identical, so probing leaks nothing.
    #[error("unknown or already-settled activation")]
    UnknownActivation,
    /// The delegation's step budget was already exhausted: admitting a
    /// child that may not take one step would burn the parent's slot
    /// for nothing.
    #[error("step budget exhausted: the delegation grants no steps")]
    StepBudgetExhausted,
}

/// What an interrupt request reported. Interrupting is idempotent: an
/// already-settled activation reports so instead of erroring. The
/// vocabulary lives in the CONTRACT (the control tools consume it
/// through the [`SubagentInterrupt`] seam); re-exported here so the
/// manager's own callers keep one import path.
pub use prax_contract::orchestration::InterruptReport;

/// The maximum delegation depth, period.
#[must_use]
pub fn max_depth() -> u32 {
    3
}

/// How many recently settled activations the manager keeps in memory.
/// Once a terminal is durably appended, the LEDGER is the record; the
/// window only keeps the post-settle answers cheap (interrupt
/// idempotency for the owner, lineage depth and tool allowance for a
/// re-delegating child, settled checks) without a long-lived serve
/// process accumulating settled activations forever. Past the window,
/// the manager denies identically to unknown — no existence leak — and
/// the ledger-backed control tools carry the honest answer from the
/// durable record.
pub const SETTLED_CACHE_LIMIT: usize = 64;

/// The manager's in-memory state under its one lock: the live
/// activations (slots, lineage, interrupt tokens) plus the bounded
/// settled window.
#[derive(Default)]
struct Inner {
    live: BTreeMap<String, LiveActivation>,
    /// The most recent settled activations, keyed by activation id, in
    /// settle order — never more than [`SETTLED_CACHE_LIMIT`].
    settled: BTreeMap<String, SettledActivation>,
    settled_order: VecDeque<String>,
}

#[derive(Debug, Clone)]
struct LiveActivation {
    parent: AgentId,
    parent_session: SessionId,
    /// The child agent this activation created — the lookup key for the
    /// lineage depth when that child itself delegates.
    child: AgentId,
    /// The activation's true delegation depth (its parent's depth + 1).
    depth: u32,
    /// The activation's effective tool allowance — what this child may
    /// grant ITS own children (they never get more than their parent).
    allowed_tools: Option<Vec<String>>,
    /// Reserved while a settle append is in flight, so racing settles
    /// stay exactly-once; released again if the append is refused, so a
    /// retry can still ledger the terminal.
    settling: bool,
    /// Minted with the activation; [`SubagentManagerService::interrupt`]
    /// flips it and the settle path records
    /// [`SubagentStop::Interrupted`] for the flip.
    cancellation: CancellationToken,
}

/// One settled activation inside the bounded window: just what the
/// post-settle answers need (ownership, lineage, allowance).
#[derive(Debug, Clone)]
struct SettledActivation {
    parent: AgentId,
    child: AgentId,
    depth: u32,
    allowed_tools: Option<Vec<String>>,
}

/// The delegation manager: activations, budgets, and lifecycles for
/// the subagent surface.
pub struct SubagentManagerService {
    sessions: Arc<dyn SessionStore>,
    inner: Mutex<Inner>,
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
    pub fn new(sessions: Arc<dyn SessionStore>) -> Self {
        Self {
            sessions,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Open an activation: validate budget + depth + tool allowance,
    /// reserve the parent's concurrency slot (checks and reservation
    /// are ONE atomic decision), ledger the intent (subagent/activated
    /// in the PARENT's log — durable before the child starts), then hand
    /// the job to the executor and settle its single terminal
    /// (subagent/settled). The job carries a fresh cancellation token
    /// (one per activation): [`SubagentManagerService::interrupt`] flips
    /// it and the settle path then records the interrupt.
    ///
    /// The delegation depth AND the tool allowance are the manager's own
    /// lineage records, not the caller's claims: when the parent is
    /// itself a child this manager activated (live, or inside the
    /// bounded settled window), the new child sits one level below that
    /// activation, and its effective tool allowance is the INTERSECTION
    /// of the parent activation's own allowance with what this
    /// delegation asks for ([`intersect_allowed`]) — a restricted child
    /// cannot mint a wider grandchild, whatever it asks for or leaves
    /// out. An unknown parent (a root, or a lineage this process never
    /// opened) stands by its claims. Either way the depth ceiling is
    /// enforced, so recursive delegation terminates.
    ///
    /// # Errors
    ///
    /// [`SubagentError::DepthCeiling`] / [`SubagentError::StepBudgetExhausted`]
    /// / [`SubagentError::ConcurrencyCap`] refuse before anything is
    /// ledgered; [`SubagentError::Session`] if an append is refused (the
    /// reservation is rolled back, so a refused write never consumes the
    /// parent's budget).
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    pub fn start(
        &self,
        request: &ActivationRequest,
        executor: &dyn crate::subagents::ChildExecutor,
    ) -> Result<ChildOutcome, SubagentError> {
        // Durable intent in the PARENT's log before the child exists.
        let cancellation = CancellationToken::new();
        let mut job = ActivationJob {
            activation: ActivationId(uuid::Uuid::new_v4()),
            child: AgentId(uuid::Uuid::new_v4()),
            child_session: SessionId(uuid::Uuid::new_v4()),
            request: request.clone(),
            cancellation: cancellation.clone(),
        };

        // Check depth, step budget, and the cap; take the slot — all in
        // ONE lock scope: racing starts must not both pass a count (or
        // a lineage record) that predates either reservation.
        {
            let mut inner = self.inner.lock().expect("subagent lock poisoned");
            // Lineage: live first, then the bounded settled window (a
            // child always delegates while its own activation is live;
            // the window only covers the recent-settled edges honestly).
            let parent_record = inner
                .live
                .values()
                .find(|live| live.child == request.parent)
                .map(|live| (live.depth, live.allowed_tools.clone()))
                .or_else(|| {
                    inner
                        .settled
                        .values()
                        .find(|settled| settled.child == request.parent)
                        .map(|settled| (settled.depth, settled.allowed_tools.clone()))
                });
            let true_depth = parent_record
                .as_ref()
                .map_or(request.depth, |(depth, _)| depth + 1);
            if true_depth >= max_depth() {
                return Err(SubagentError::DepthCeiling { depth: true_depth });
            }
            if request.budget.max_steps == 0 {
                return Err(SubagentError::StepBudgetExhausted);
            }
            let live_for_parent = inner
                .live
                .values()
                .filter(|live| live.parent == request.parent)
                .count();
            let allowed = usize::try_from(request.budget.max_concurrent).unwrap_or(usize::MAX);
            if live_for_parent >= allowed {
                return Err(SubagentError::ConcurrencyCap {
                    allowed: request.budget.max_concurrent,
                });
            }
            // Children never get more than their parent (contract §6):
            // the job's allowance is the intersected set, so the child
            // turn's advertisement and dispatch both run under it.
            let effective_tools = intersect_allowed(
                parent_record
                    .as_ref()
                    .and_then(|(_, tools)| tools.as_deref()),
                request.allowed_tools.as_deref(),
            );
            job.request.allowed_tools.clone_from(&effective_tools);
            inner.live.insert(
                job.activation.0.to_string(),
                LiveActivation {
                    parent: AgentId(request.parent.0),
                    parent_session: SessionId(request.parent_session.0),
                    child: AgentId(job.child.0),
                    depth: true_depth,
                    allowed_tools: effective_tools,
                    settling: false,
                    cancellation,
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
                .live
                .remove(&job.activation.0.to_string());
            return Err(SubagentError::Session(error));
        }

        // Execute to exactly one terminal.
        let outcome = executor.run(job);
        self.settle(outcome, now_millis())
    }

    /// Settle one activation: exactly-once, ledgered in the parent's
    /// log (subagent/settled). AUDIT BEFORE MUTATION: the durable
    /// terminal lands first; the in-memory eviction commits only on
    /// success — a refused append leaves the activation honestly
    /// unsettled and settable again, never evicted with the ledger
    /// event lost. On success the LIVE record is evicted (the ledger is
    /// the record now) and the activation moves into the bounded
    /// settled window ([`SETTLED_CACHE_LIMIT`]).
    ///
    /// # Errors
    ///
    /// [`SubagentError::UnknownActivation`] for unknown/double settles;
    /// [`SubagentError::Session`] if the append is refused (the settle
    /// reservation is released, so a retry can ledger the terminal).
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
        let (parent_session, stop) = {
            let mut inner = self.inner.lock().expect("subagent lock poisoned");
            let Some(live) = inner.live.get_mut(&key) else {
                return Err(SubagentError::UnknownActivation);
            };
            if live.settling {
                return Err(SubagentError::UnknownActivation);
            }
            live.settling = true;
            // A flipped token is a delivered interrupt: exactly one
            // terminal, recorded as the interrupt it was — never the
            // natural stop the child raced back with.
            let stop = if live.cancellation.is_cancelled() {
                SubagentStop::Interrupted
            } else {
                outcome.stop
            };
            (SessionId(live.parent_session.0), stop)
        };
        let committed = self.sessions.open(&parent_session).and_then(|session| {
            session.append(
                vec![SessionEventData::Subagent(SubagentEvent::Settled {
                    activation: ActivationId(outcome.activation.0),
                    stop,
                })],
                now,
            )
        });
        match committed {
            Ok(_) => {
                // The terminal is durable: the ledger is the record.
                // Evict the live record and keep the activation in the
                // bounded settled window for the post-settle answers.
                let mut inner = self.inner.lock().expect("subagent lock poisoned");
                if let Some(live) = inner.live.remove(&key) {
                    inner.settled.insert(
                        key.clone(),
                        SettledActivation {
                            parent: live.parent,
                            child: live.child,
                            depth: live.depth,
                            allowed_tools: live.allowed_tools,
                        },
                    );
                    inner.settled_order.push_back(key);
                    while inner.settled_order.len() > SETTLED_CACHE_LIMIT {
                        let Some(oldest) = inner.settled_order.pop_front() else {
                            break;
                        };
                        inner.settled.remove(&oldest);
                    }
                }
            }
            Err(error) => {
                // The terminal never landed: release the reservation so
                // the activation stays unsettled — a retry can still
                // ledger the terminal.
                if let Some(live) = self
                    .inner
                    .lock()
                    .expect("subagent lock poisoned")
                    .live
                    .get_mut(&key)
                {
                    live.settling = false;
                }
                return Err(SubagentError::Session(error));
            }
        }
        Ok(ChildOutcome { stop, ..outcome })
    }

    /// Interrupt one activation on the caller's behalf.
    ///
    /// Ownership follows the parent binding: only the agent that opened
    /// the activation may interrupt it. Unknown and foreign ids deny
    /// identically — the same [`InterruptRefused`] — so probing ids
    /// confirms neither existence nor settledness. On success the
    /// activation's cancellation token flips; its single terminal then
    /// settles [`SubagentStop::Interrupted`] instead of the child's
    /// natural stop. Interrupting an activation that already settled is
    /// an honest idempotent no-op ([`InterruptReport::AlreadySettled`])
    /// while it stays inside the bounded settled window
    /// ([`SETTLED_CACHE_LIMIT`]); past the window the manager denies
    /// identically to unknown — no existence leak — and the
    /// ledger-backed control tools carry the honest answer from the
    /// durable record.
    ///
    /// # Errors
    ///
    /// [`InterruptRefused`] for unknown, foreign, and window-evicted ids
    /// (identically — no existence leak).
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    pub fn interrupt(
        &self,
        activation: &ActivationId,
        by: &AgentId,
    ) -> Result<InterruptReport, InterruptRefused> {
        let mut inner = self.inner.lock().expect("subagent lock poisoned");
        let key = activation.0.to_string();
        if let Some(live) = inner.live.get_mut(&key) {
            if live.parent != *by {
                return Err(InterruptRefused);
            }
            if live.settling {
                // A settle in flight has already decided the terminal;
                // reporting delivered would flip a token nobody reads.
                return Ok(InterruptReport::AlreadySettled);
            }
            live.cancellation.cancel();
            return Ok(InterruptReport::Delivered);
        }
        // Inside the settled window: the owner still gets the honest
        // no-op; a stranger denies like unknown.
        if let Some(settled) = inner.settled.get(&key) {
            if settled.parent != *by {
                return Err(InterruptRefused);
            }
            return Ok(InterruptReport::AlreadySettled);
        }
        Err(InterruptRefused)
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
            .live
            .values()
            .filter(|live| &live.parent == parent)
            .count()
    }

    /// Whether an activation already settled, within the bounded
    /// settled window ([`SETTLED_CACHE_LIMIT`]). The durable ledger is
    /// the authoritative record; an activation settled longer ago than
    /// the window reports `false` here, and the ledger-backed control
    /// tools answer from the durable record instead.
    ///
    /// # Panics
    ///
    /// Panics if the manager lock is poisoned.
    #[must_use]
    pub fn is_settled(&self, activation: &ActivationId) -> bool {
        self.inner
            .lock()
            .expect("subagent lock poisoned")
            .settled
            .contains_key(&activation.0.to_string())
    }
}

/// The effective tool allowance of a delegation: the INTERSECTION of
/// the parent activation's own allowance and what the delegation asks
/// for. `None` means unrestricted.
///
/// - An unrestricted parent grants exactly what was asked.
/// - A RESTRICTED parent met with an unrestricted ask inherits its own
///   restriction — a missing `allowed_tools` never widens the chain.
/// - A restricted parent met with an ask keeps only the asked names
///   inside its own allowance, in the asked order, duplicates dropped.
///   Names outside the parent's allowance are silently dropped (not an
///   error): the child asked for more than it holds, and the honest
///   outcome is the tighter set, never the looser one.
/// - An empty intersection stays `Some(empty)`: a fully restricted
///   child turn sees no tools and may call none — fail closed.
fn intersect_allowed(
    parent: Option<&[String]>,
    requested: Option<&[String]>,
) -> Option<Vec<String>> {
    match (parent, requested) {
        (None, requested) => requested.map(<[String]>::to_vec),
        (Some(parent), None) => Some(parent.to_vec()),
        (Some(parent), Some(requested)) => {
            let mut allowed = Vec::new();
            for name in requested {
                if parent.contains(name) && !allowed.contains(name) {
                    allowed.push(name.clone());
                }
            }
            Some(allowed)
        }
    }
}

/// The CONTRACT binding: the control tools drive the manager through
/// the [`SubagentInterrupt`] seam, so ownership denials come from here
/// — the single source of truth — and are never re-derived in a tool.
impl SubagentInterrupt for SubagentManagerService {
    fn interrupt(
        &self,
        activation: &ActivationId,
        by: &AgentId,
    ) -> Result<prax_contract::orchestration::InterruptReport, InterruptRefused> {
        Self::interrupt(self, activation, by)
    }
}
