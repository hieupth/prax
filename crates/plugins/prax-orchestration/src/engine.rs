//! prax-workflow-engine-linux — executes DAGs through child agents.
//!
//! # What this crate is
//!
//! The selected `prax/workflow-engine`: it runs a validated
//! [`WorkflowSpec`] to exactly one terminal. The rules that make it
//! safe:
//!
//! - **orchestration only through the `SubagentManager`** — every node is
//!   a child activation; the engine never runs a second agent loop,
//!   never calls OS/network tools itself, never evals model-authored
//!   code in this process;
//! - **whole-DAG validation before the first node** (the spec crate
//!   refuses broken graphs before the engine sees them);
//! - **bounded parallelism** — ready nodes run up to a configurable
//!   width, each awaiting its dependencies;
//! - **resume reuses only proven-settled nodes** — the ledger's
//!   `workflow/node-settled` events name the real DAG node ids, and
//!   resume reads that set (never a settlement count, never a schedule
//!   replay);
//! - **terminal is exactly one of** `Completed | Cancelled | Failed |
//!   NeedsReconciliation`, and a node whose effect settled but whose
//!   record did not land surfaces as `NeedsReconciliation`, never a
//!   silent success.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-workflow-engine-linux
//! cargo clippy -p prax-workflow-engine-linux --all-targets -- -D warnings
//! ```

use std::collections::BTreeSet;

use crate::dag::WorkflowSpec;
use crate::manager::{ActivationRequest, Budget, SubagentManagerService};
use crate::run::{RunError, RunHandle, WorkflowService};
use crate::subagents::ChildExecutor;
use prax_contract::orchestration::{WorkflowRunId, WorkflowStop};
use prax_contract::session::AgentId;
use prax_contract::session::WorkflowNodeOutcome;

/// Engine configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// How many ready nodes may run at once.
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
    /// The run could not be opened or ledgered.
    #[error("run: {0}")]
    Run(String),
    /// The requested run lifecycle conflicts with the run's committed
    /// ledger state — an unknown run id, a spec digest that differs from
    /// the run's recorded one, or a run that already settled. Distinct
    /// from [`EngineError::Run`]: the ledger is healthy, the caller's
    /// request contradicts what it committed, so retrying unchanged can
    /// never succeed.
    #[error("refused: {0}")]
    Refused(String),
}

/// The engine (`prax/workflow-engine`).
pub struct WorkflowEngine {
    runs: std::sync::Arc<WorkflowService>,
    manager: std::sync::Arc<SubagentManagerService>,
    executor: std::sync::Arc<dyn ChildExecutor>,
    config: EngineConfig,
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
        }
    }

    /// Execute one workflow: open the run, drive ready nodes in waves
    /// (bounded width, dependencies respected), settle each node as its
    /// child completes, and settle the run with exactly one terminal.
    /// A failing node settles the run `Failed` (bounded: siblings in
    /// flight finish their current activation, no new ones start).
    ///
    /// # Errors
    ///
    /// [`EngineError::Run`] for ledger failures — a failed NODE is a
    /// workflow terminal, not an engine error.
    pub fn execute(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
    ) -> Result<WorkflowStop, EngineError> {
        let handle: RunHandle = self
            .runs
            .open(parent, session, spec)
            .map_err(|error| EngineError::Run(error.to_string()))?;
        let mut settled: BTreeSet<String> = BTreeSet::new();
        self.drive(parent, session, spec, &handle, &mut settled)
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
            .map_err(|error| EngineError::Run(error.to_string()))
    }

    /// Resume an interrupted run: rebuild the settled set from the
    /// ledger's `workflow/node-settled` events — their REAL DAG node
    /// ids, never a settlement count, never a schedule replay — and
    /// continue from the first unsettled node.
    ///
    /// Gates, in order: the ledger's recorded spec digest must match
    /// this spec (a different spec refuses, as for a fresh run); a run
    /// that already settled refuses re-resume unless every node
    /// settled, in which case the recorded terminal comes back
    /// untouched — nothing re-executes, nothing re-appends.
    ///
    /// # Errors
    ///
    /// [`EngineError::Refused`] for the lifecycle refusals — an unknown
    /// run id, a digest conflict, a settled run with unsettled nodes;
    /// [`EngineError::Run`] for ledger failures.
    pub fn resume(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
        run: &WorkflowRunId,
    ) -> Result<WorkflowStop, EngineError> {
        let handle = RunHandle {
            run: run.clone(),
            session: prax_contract::session::SessionId(session.0),
            digest: spec.digest(),
        };
        let state = self
            .runs
            .resume_state(&handle)
            .map_err(|error| match error {
                RunError::UnknownRun => {
                    EngineError::Refused(format!("unknown workflow run {}", run.0))
                }
                other => EngineError::Run(other.to_string()),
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
                return Ok(stop);
            }
            return Err(EngineError::Refused(format!(
                "run {} already settled {stop:?}; refusing re-resume",
                run.0
            )));
        }
        let mut settled = state.settled;
        self.drive(parent, session, spec, &handle, &mut settled)
    }

    /// Drive ready nodes in bounded waves (at most `width` in flight,
    /// dependencies respected) until a terminal: each node's child runs
    /// through the manager and settles as it finishes, a failed node
    /// settles the run `Failed`, and an exhausted DAG settles
    /// `Completed`. The settled set grows as proven settlements land.
    ///
    /// # Errors
    ///
    /// [`EngineError::Run`] for ledger failures.
    fn drive(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
        handle: &RunHandle,
        settled: &mut BTreeSet<String>,
    ) -> Result<WorkflowStop, EngineError> {
        let mut terminal: Option<WorkflowStop> = None;
        while terminal.is_none() {
            let ready = spec.ready_nodes(settled);
            if ready.is_empty() {
                terminal = Some(WorkflowStop::Completed);
                break;
            }
            // Bounded wave: at most `width` nodes in flight.
            let wave: Vec<_> = ready
                .into_iter()
                .take(usize::try_from(self.config.width).unwrap_or(1))
                .collect();
            for node in wave {
                let request = ActivationRequest {
                    parent: AgentId(parent.0),
                    parent_session: prax_contract::session::SessionId(session.0),
                    task: node.task.clone(),
                    depth: 1,
                    budget: Budget::default(),
                };
                let outcome = self.manager.start(&request, self.executor.as_ref());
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
                self.runs
                    .settle_node(
                        handle,
                        &node.id,
                        node_outcome,
                        detail,
                        prax_sessions::core::now_millis(),
                    )
                    .map_err(|error| EngineError::Run(error.to_string()))?;
                if node_outcome == WorkflowNodeOutcome::Failed {
                    terminal = Some(WorkflowStop::Failed);
                    break;
                }
                settled.insert(node.id.clone());
            }
        }
        let stop = terminal.unwrap_or(WorkflowStop::NeedsReconciliation);
        self.runs
            .settle_run(handle, stop, prax_sessions::core::now_millis())
            .map_err(|error| EngineError::Run(error.to_string()))?;
        Ok(stop)
    }
}
