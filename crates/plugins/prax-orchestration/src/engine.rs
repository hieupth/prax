//! The workflow engine — executes a validated DAG through child agents.
//!
//! # What this module is
//!
//! Part of the `prax-orchestration` crate (the selected
//! `prax/workflow-engine`): it runs a validated [`WorkflowSpec`] to
//! exactly one terminal. The rules that make it safe:
//!
//! - **orchestration only through the `SubagentManager`** — every node is
//!   a child activation; the engine never runs a second agent loop,
//!   never calls OS/network tools itself, never evals model-authored
//!   code in this process;
//! - **whole-DAG validation before the first node** (the spec module
//!   refuses broken graphs before the engine sees them);
//! - **bounded parallelism** — ready nodes run up to a configurable
//!   width, each awaiting its dependencies; a width below 1 is refused,
//!   never hung;
//! - **delegation is policy-checked** — with a [`ChildCeiling`] bound,
//!   the run's node delegations are admitted only under the same
//!   ceiling the `task` tool answers to (children never get more than
//!   their parent), so the workflow surface cannot bypass the policy;
//! - **resume reuses only proven-settled nodes** — the ledger's
//!   `workflow/node-settled` events name the real DAG node ids, and
//!   resume reads that set (never a settlement count, never a schedule
//!   replay);
//! - **terminal is exactly one of** `Completed | Cancelled | Failed |
//!   NeedsReconciliation`; `NeedsReconciliation` fires when a node's
//!   `workflow/node-settled` append is refused after its wave ran — the
//!   child's effect cannot be un-run and no outcome may be invented, so
//!   the terminal names the uncertainty instead of leaving the run
//!   terminal-less or lying.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-orchestration
//! cargo clippy -p prax-orchestration --all-targets -- -D warnings
//! ```

use std::collections::BTreeSet;

use crate::dag::WorkflowSpec;
use crate::manager::{
    ActivationRequest, Budget, ChildOutcome, SubagentError, SubagentManagerService,
};
use crate::run::{RunError, RunHandle, WorkflowService};
use crate::subagents::ChildExecutor;
use prax_contract::orchestration::{WorkflowRunId, WorkflowStop};
use prax_contract::session::AgentId;
use prax_contract::session::WorkflowNodeOutcome;
use prax_contract::tool::{ChildCeiling, GateVerdict};

/// Engine configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// How many ready nodes may run at once. Must be at least 1: a
    /// width of 0 admits no node ever, so the engine refuses it
    /// ([`EngineError::Config`]) instead of spinning on empty waves.
    pub width: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { width: 2 }
    }
}

/// Engine failure (never a workflow terminal — those live on the run).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum EngineError {
    /// The run could not be opened or ledgered. `run` carries the run's
    /// id when the failure hit a run that had already opened — the
    /// caller can resume it once the ledger is healthy again.
    #[error("run: {detail}")]
    Run {
        /// What the ledger path refused.
        detail: String,
        /// The run the failure belongs to, when one had opened.
        run: Option<WorkflowRunId>,
    },
    /// The requested run lifecycle conflicts with the run's committed
    /// ledger state — an unknown run id, a spec digest that differs from
    /// the run's recorded one, or a run that already settled. Distinct
    /// from [`EngineError::Run`]: the ledger is healthy, the caller's
    /// request contradicts what it committed, so retrying unchanged can
    /// never succeed.
    #[error("refused: {0}")]
    Refused(String),
    /// The engine configuration itself is unusable — a run under it
    /// could never terminate. Nothing was ledgered.
    #[error("engine config: {0}")]
    Config(String),
    /// The child ceiling refused the run's delegations before anything
    /// executed: children never get more than their parent (contract
    /// §6), whatever surface starts them.
    #[error("delegation policy: {0}")]
    Policy(String),
}

/// One workflow node's settled outcome, as an execution reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeReport {
    /// The DAG node id from the spec.
    pub node: String,
    /// How the node settled.
    pub outcome: WorkflowNodeOutcome,
    /// Why a non-completed node settled as it did — the child's error
    /// text or stop reason, as the ledger recorded it.
    pub detail: Option<String>,
}

/// What one engine execution (fresh or resumed) settled: the run id —
/// the resume key for an interrupted run — its single terminal, and
/// the per-node outcomes THIS execution settled, in settle order.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    /// The workflow run id; pass it back through
    /// [`WorkflowEngine::resume`] (or the `workflow` tool's `resume`
    /// argument) to continue an interrupted run.
    pub run: WorkflowRunId,
    /// The run's single terminal.
    pub stop: WorkflowStop,
    /// The nodes this execution settled. Nodes settled by an earlier
    /// (interrupted) execution are reused silently — the ledger, not
    /// this list, is the whole history.
    pub nodes: Vec<NodeReport>,
}

/// The engine (`prax/workflow-engine`).
pub struct WorkflowEngine {
    runs: std::sync::Arc<WorkflowService>,
    manager: std::sync::Arc<SubagentManagerService>,
    executor: std::sync::Arc<dyn ChildExecutor>,
    config: EngineConfig,
    /// The child ceiling bound by the composition root. `None` admits
    /// node delegations without a per-delegation ceiling; the manager's
    /// depth and budget gates still bound every child.
    ceiling: Option<std::sync::Arc<dyn ChildCeiling>>,
}

impl std::fmt::Debug for WorkflowEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowEngine")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl WorkflowEngine {
    /// Build over the run registry, the subagent manager, and the child
    /// executor.
    #[must_use]
    pub fn new(
        runs: std::sync::Arc<WorkflowService>,
        manager: std::sync::Arc<SubagentManagerService>,
        executor: std::sync::Arc<dyn ChildExecutor>,
        config: EngineConfig,
    ) -> Self {
        Self {
            runs,
            manager,
            executor,
            config,
            ceiling: None,
        }
    }

    /// Bind the child ceiling: the run's node delegations are admitted
    /// only under the policy's intersected ceiling (children never get
    /// more than their parent), whatever surface starts them.
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: std::sync::Arc<dyn ChildCeiling>) -> Self {
        self.ceiling = Some(ceiling);
        self
    }

    /// Refuse an unusable configuration or a policy-denied delegation
    /// BEFORE anything runs: a wave width of 0 admits no node (the
    /// drive loop would spin forever on empty waves), and a denied
    /// delegation never opens a run just to refuse it.
    ///
    /// # Errors
    ///
    /// [`EngineError::Config`] for an unusable width;
    /// [`EngineError::Policy`] when the ceiling denies the delegation.
    fn ensure_admissible(&self) -> Result<(), EngineError> {
        if self.config.width == 0 {
            return Err(EngineError::Config(
                "wave width must be at least 1; a width of 0 can never admit a node".to_owned(),
            ));
        }
        if let Some(ceiling) = &self.ceiling {
            // Workflow nodes delegate through the SAME `task` tool the
            // ceiling was composed for — the verdict is about the
            // delegation, not the surface that asked for it.
            if let GateVerdict::Deny { reason } = ceiling.ceiling(&crate::task_tool::task_name()) {
                return Err(EngineError::Policy(reason));
            }
        }
        Ok(())
    }

    /// Execute one workflow: open the run, drive ready nodes in waves —
    /// each wave runs up to `width` children concurrently and joins
    /// before its nodes settle in wave order — and settle the run with
    /// exactly one terminal. A failing node settles the run `Failed`
    /// after its wave joins: every sibling of the failed wave is
    /// settled with its TRUE outcome first (a completed sibling's
    /// effect already ran, so a resume must never re-run it), and no
    /// new wave starts. A refused node-settlement append settles the
    /// run `NeedsReconciliation` — the child's effect already ran, and
    /// the terminal must say so.
    ///
    /// # Errors
    ///
    /// [`EngineError::Config`] for an unusable width;
    /// [`EngineError::Policy`] for a ceiling denial (nothing runs);
    /// [`EngineError::Run`] for ledger failures on the run open and the
    /// terminal append — a failed NODE is a workflow terminal, not an
    /// engine error.
    pub fn execute(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
    ) -> Result<RunOutcome, EngineError> {
        self.ensure_admissible()?;
        let handle: RunHandle =
            self.runs
                .open(parent, session, spec)
                .map_err(|error| EngineError::Run {
                    detail: error.to_string(),
                    run: None,
                })?;
        let mut settled: BTreeSet<String> = BTreeSet::new();
        let (stop, nodes) = self.drive(parent, session, spec, &handle, &mut settled)?;
        Ok(RunOutcome {
            run: handle.run.clone(),
            stop,
            nodes,
        })
    }

    /// Test support: open a run handle without executing (so tests can
    /// construct resume scenarios precisely).
    ///
    /// # Errors
    ///
    /// Same as [`WorkflowService::open`].
    pub fn runs_open_for_test(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
    ) -> Result<RunHandle, EngineError> {
        self.runs
            .open(parent, session, spec)
            .map_err(|error| EngineError::Run {
                detail: error.to_string(),
                run: None,
            })
    }

    /// Resume an interrupted run: rebuild the settled set from the
    /// ledger's `workflow/node-settled` events — their REAL DAG node
    /// ids, never a settlement count, never a schedule replay — and
    /// continue from the first unsettled node.
    ///
    /// Gates, in order: the ledger's recorded spec digest must match
    /// this spec (a different spec refuses, as for a fresh run); a run
    /// that already settled refuses re-resume unless every node
    /// settled (the recorded terminal comes back untouched — nothing
    /// re-executes, nothing re-appends) or the recorded terminal is
    /// `Failed` (a failed run with unsettled nodes resumes: the failed
    /// node re-runs, its completed siblings never do).
    ///
    /// # Errors
    ///
    /// [`EngineError::Refused`] for the lifecycle refusals — an unknown
    /// run id, a digest conflict, a non-failed run that already settled
    /// with unsettled nodes;
    /// [`EngineError::Config`] / [`EngineError::Policy`] as for
    /// [`WorkflowEngine::execute`]; [`EngineError::Run`] for ledger
    /// failures (with the run id attached — the run is resumable once
    /// the ledger is healthy again).
    pub fn resume(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
        run: &WorkflowRunId,
    ) -> Result<RunOutcome, EngineError> {
        self.ensure_admissible()?;
        let handle = RunHandle {
            run: run.clone(),
            session: prax_contract::session::SessionId(session.0),
        };
        let state = self
            .runs
            .resume_state(&handle)
            .map_err(|error| match error {
                RunError::UnknownRun => {
                    EngineError::Refused(format!("unknown workflow run {}", run.0))
                }
                other => EngineError::Run {
                    detail: other.to_string(),
                    run: Some(run.clone()),
                },
            })?;
        if state.spec_hash != spec.digest() {
            return Err(EngineError::Refused(
                "resume with a different spec is a digest conflict".to_owned(),
            ));
        }
        if let Some(stop) = state.terminal {
            if spec.ready_nodes(&state.settled).is_empty() {
                // Every node settled: the terminal is already recorded —
                // returning it again must not append a second one.
                return Ok(RunOutcome {
                    run: run.clone(),
                    stop,
                    nodes: Vec::new(),
                });
            }
            if stop != WorkflowStop::Failed {
                return Err(EngineError::Refused(format!(
                    "run {} already settled {stop:?}; refusing re-resume",
                    run.0
                )));
            }
            // A FAILED run with unsettled nodes RESUMES: the failure
            // stopped the run, it did not end its story. The failed
            // node re-runs (its settlement is not reusable), its
            // completed siblings never do — their proven settlements
            // are exactly what the settled set carries, so a retry
            // never re-executes children whose effects already ran.
            // The resumed run appends its own terminal; the ledger's
            // append-only history stays the truth.
        }
        let mut settled = state.settled;
        let (stop, nodes) = self.drive(parent, session, spec, &handle, &mut settled)?;
        Ok(RunOutcome {
            run: run.clone(),
            stop,
            nodes,
        })
    }

    /// Drive ready nodes in bounded waves — each wave runs up to
    /// `width` children CONCURRENTLY (one thread per child) and joins
    /// before any node settles — until a terminal: settlements land in
    /// deterministic wave order, a failed node settles the run `Failed`
    /// AFTER its whole wave is settled with true outcomes (a completed
    /// sibling's effect already ran; its record must exist so a resume
    /// never re-executes it), and an exhausted DAG settles `Completed`.
    /// The settled set grows as proven settlements land.
    ///
    /// A refused `workflow/node-settled` append settles the run
    /// [`WorkflowStop::NeedsReconciliation`]: the wave had already
    /// joined, so the child's effect ran and no outcome may be
    /// invented.
    ///
    /// # Errors
    ///
    /// [`EngineError::Run`] for ledger failures on the terminal append;
    /// a refused node settlement's text rides along if the terminal
    /// append fails too.
    fn drive(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
        handle: &RunHandle,
        settled: &mut BTreeSet<String>,
    ) -> Result<(WorkflowStop, Vec<NodeReport>), EngineError> {
        let mut reports: Vec<NodeReport> = Vec::new();
        loop {
            let ready = spec.ready_nodes(settled);
            if ready.is_empty() {
                // An exhausted DAG: every node settled `Completed`.
                let stop = self.settle_run_terminal(handle, WorkflowStop::Completed, None)?;
                return Ok((stop, reports));
            }
            // Bounded wave: at most `width` nodes in flight.
            let wave: Vec<_> = ready
                .into_iter()
                .take(usize::try_from(self.config.width).unwrap_or(1))
                .collect();
            // The wave starts up to `width` children against ONE
            // parent, so the per-parent cap the manager enforces
            // atomically with the slot reservation must admit the whole
            // wave — otherwise the cap, not the configured width, would
            // bound the run, and a cap refusal would settle a healthy
            // node `Failed`.
            let default_budget = Budget::default();
            let budget = Budget {
                max_concurrent: default_budget.max_concurrent.max(self.config.width),
                ..default_budget
            };
            let requests: Vec<ActivationRequest> = wave
                .iter()
                .map(|node| ActivationRequest {
                    parent: AgentId(parent.0),
                    parent_session: prax_contract::session::SessionId(session.0),
                    task: node.task.clone(),
                    depth: 1,
                    budget,
                    // Workflow waves carry no per-node route or tool
                    // override — nodes run on the shared defaults.
                    route: None,
                    allowed_tools: None,
                })
                .collect();
            let outcomes = self.run_wave(&requests);
            let mut failed = false;
            for (node, outcome) in wave.iter().zip(outcomes) {
                // RED-TEAM: a child failure used to collapse to a bare
                // `Failed` — the error text died with the match, so the
                // model/resume path never learned WHY the node died.
                let (node_outcome, detail) = match outcome {
                    Ok(child)
                        if child.stop == prax_contract::orchestration::SubagentStop::Completed =>
                    {
                        (WorkflowNodeOutcome::Completed, None)
                    }
                    Ok(child) => (
                        WorkflowNodeOutcome::Failed,
                        Some(format!("child stopped: {:?}", child.stop)),
                    ),
                    Err(error) => (WorkflowNodeOutcome::Failed, Some(error.to_string())),
                };
                let recorded = self.runs.settle_node(
                    handle,
                    &node.id,
                    node_outcome,
                    detail.clone(),
                    prax_contract::session::now_millis(),
                );
                if let Err(error) = recorded {
                    // The wave joined before any settle, so this node's
                    // effect already ran — only its record was refused.
                    // The honest terminal is NeedsReconciliation: never
                    // a silent success, never a terminal-less run.
                    let stop = self.settle_run_terminal(
                        handle,
                        WorkflowStop::NeedsReconciliation,
                        Some(error.to_string()),
                    )?;
                    return Ok((stop, reports));
                }
                reports.push(NodeReport {
                    node: node.id.clone(),
                    outcome: node_outcome,
                    detail,
                });
                if node_outcome == WorkflowNodeOutcome::Failed {
                    // Keep settling the rest of THIS wave before the
                    // run stops: the wave joined, so every remaining
                    // sibling's effect already ran too — dropping its
                    // outcome would make a same-spec retry re-execute a
                    // child whose work already happened. The failure
                    // stays terminal (no new wave starts); the failed
                    // node itself re-runs on a resume by design.
                    failed = true;
                    continue;
                }
                settled.insert(node.id.clone());
            }
            if failed {
                let stop = self.settle_run_terminal(handle, WorkflowStop::Failed, None)?;
                return Ok((stop, reports));
            }
        }
    }

    /// Run one wave's children concurrently — one thread per child,
    /// joined before any node settles. `manager.start` is `&self` with
    /// its cap-check-plus-reservation in one lock scope (concurrent
    /// starts cannot both pass the same slot) and its settle path
    /// locked and audit-before-mutation; the shipped child bridge
    /// builds its own runtime on a thread with no ambient one (the W1
    /// guard), so fresh threads are safe.
    ///
    /// # Panics
    ///
    /// Panics if a child thread panicked — the same profile as the
    /// sequential engine: the panicked child's activation stays open in
    /// the manager and the panic surfaces to the caller.
    fn run_wave(&self, requests: &[ActivationRequest]) -> Vec<Result<ChildOutcome, SubagentError>> {
        std::thread::scope(|scope| {
            let threads: Vec<_> = requests
                .iter()
                .map(|request| {
                    scope.spawn(move || self.manager.start(request, self.executor.as_ref()))
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().expect("a workflow child thread panicked"))
                .collect()
        })
    }

    /// Append the run's single terminal and return it. `refused_record`
    /// is a node settlement the ledger refused after its child ran;
    /// its text survives into the engine error if the terminal append
    /// fails too — the ledger is never left terminal-less with no trace
    /// of why. The error carries the run id: the run EXISTS, and its
    /// caller must be able to resume it after the ledger recovers.
    fn settle_run_terminal(
        &self,
        handle: &RunHandle,
        stop: WorkflowStop,
        refused_record: Option<String>,
    ) -> Result<WorkflowStop, EngineError> {
        self.runs
            .settle_run(handle, stop, prax_contract::session::now_millis())
            .map_err(|error| match refused_record {
                Some(record) => EngineError::Run {
                    detail: format!(
                        "a node settlement was refused after its child ran ({record}); \
                         the terminal append also failed: {error}"
                    ),
                    run: Some(handle.run.clone()),
                },
                None => EngineError::Run {
                    detail: error.to_string(),
                    run: Some(handle.run.clone()),
                },
            })?;
        Ok(stop)
    }
}
