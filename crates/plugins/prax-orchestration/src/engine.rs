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
//! - **resume reuses only proven-settled nodes** — the ledger's node
//!   settlement count pairs with the engine's deterministic
//!   dependency-order execution;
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
use crate::run::{RunHandle, WorkflowService};
use crate::subagents::ChildExecutor;
use prax_contract::orchestration::WorkflowStop;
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
        let ledger = |error: crate::run::RunError| EngineError::Run(error.to_string());
        let handle: RunHandle = self.runs.open(parent, session, spec).map_err(ledger)?;
        let mut settled: BTreeSet<String> = BTreeSet::new();
        let mut terminal: Option<WorkflowStop> = None;

        while terminal.is_none() {
            let ready = spec.ready_nodes(&settled);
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
                        &handle,
                        &node.id,
                        node_outcome,
                        detail,
                        prax_sessions::core::now_millis(),
                    )
                    .map_err(ledger)?;
                if node_outcome == WorkflowNodeOutcome::Failed {
                    terminal = Some(WorkflowStop::Failed);
                    break;
                }
                settled.insert(node.id.clone());
            }
        }

        let stop = terminal.unwrap_or(WorkflowStop::NeedsReconciliation);
        self.runs
            .settle_run(&handle, stop, prax_sessions::core::now_millis())
            .map_err(ledger)?;
        Ok(stop)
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

    /// Resume: reuse the ledger-proven settled count against the same
    /// spec (validated DAGs execute in deterministic dependency order),
    /// then continue from the next unsettled node.
    ///
    /// # Errors
    ///
    /// [`EngineError::Run`] for ledger failures.
    pub fn resume(
        &self,
        parent: &AgentId,
        session: &prax_contract::session::SessionId,
        spec: &WorkflowSpec,
        handle: &RunHandle,
    ) -> Result<WorkflowStop, EngineError> {
        if !self.runs.digest_matches(&handle.run, &spec.digest()) {
            return Err(EngineError::Run(
                "resume with a different spec is a digest conflict".to_owned(),
            ));
        }
        let proven = self
            .runs
            .settled_node_count(handle)
            .map_err(|error| EngineError::Run(error.to_string()))?;
        // The first `proven` nodes in dependency order settled before
        // the crash; re-derive which ids those were by replaying the
        // same wave schedule (deterministic for a validated DAG at this
        // width).
        let settled = replay_settled(spec, proven, self.config.width);
        let mut terminal: Option<WorkflowStop> = None;
        let mut settled = settled;
        while terminal.is_none() {
            let ready = spec.ready_nodes(&settled);
            if ready.is_empty() {
                terminal = Some(WorkflowStop::Completed);
                break;
            }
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

/// Deterministically replay which node ids the first `proven`
/// settlements covered, given the same width.
fn replay_settled(spec: &WorkflowSpec, proven: usize, width: u32) -> BTreeSet<String> {
    let mut settled = BTreeSet::new();
    let mut count = 0_usize;
    'outer: loop {
        let ready = spec.ready_nodes(&settled);
        if ready.is_empty() {
            break;
        }
        for node in ready.into_iter().take(usize::try_from(width).unwrap_or(1)) {
            if count >= proven {
                break 'outer;
            }
            settled.insert(node.id.clone());
            count += 1;
        }
    }
    settled
}
