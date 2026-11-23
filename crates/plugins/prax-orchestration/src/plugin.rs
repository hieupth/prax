//! The orchestration plugin: the delegation tools behind the Cordis
//! lifecycle.
//!
//! The composition root used to mount `task` and `workflow` by hand
//! after `Host::boot` — outside the plugin lifecycle, invisible to
//! profile selection, and unrolled as a unit by nothing. This module
//! is the same registration expressed as a Cordis plugin: `prepare`
//! seals nothing but the child-turn seam, `apply` resolves its
//! dependencies from the live context and registers both tools, so an
//! apply failure aborts the boot transaction instead of leaking a
//! half-mounted stack.

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::orchestration::ChildTurnRunner;
use prax_contract::session::SessionStoreSlot;
use prax_contract::tool::{ChildCeiling, ToolRegistrySlot};

use crate::engine::{EngineConfig, WorkflowEngine};
use crate::in_process::InProcessExecutor;
use crate::manager::{Budget, SubagentManagerService};
use crate::run::WorkflowService;
use crate::subagents::ChildExecutor;
use crate::task_tool::TaskTool;
use crate::workflow_tool::WorkflowTool;

/// Failure while applying the plugin.
#[derive(Debug, thiserror::Error)]
#[error("orchestration plugin failed: {0}")]
pub struct OrchestrationPluginError(pub String);

/// Cordis plugin registering the delegation tools
/// (`tool-subagent/task`, `tool-workflow/workflow`). Apply post-boot,
/// inside the composition root's fail-closed transaction: it publishes
/// ONE service — the manager's interrupt seam under
/// `prax/subagent-manager` (the CONTRACT slot) — which is how the
/// control tools reach the manager without either plugin naming the
/// other. The child-turn seam is the CONTRACT trait — the composition
/// root resolves the selected driver and hands the runner over; this
/// crate never names the agent-loop plugin's concrete type (audit
/// V-09).
#[derive(Clone)]
pub struct OrchestrationPlugin {
    child_runner: Arc<dyn ChildTurnRunner>,
    /// The child ceiling bound by the composition root (the policy is
    /// composed there). `None` mounts `task` without a per-delegation
    /// ceiling; the executor's global gate still bounds every call.
    ceiling: Option<Arc<dyn ChildCeiling>>,
}

/// Prepared input: the sealed child-turn seam and ceiling.
pub struct OrchestrationInput {
    child_runner: Arc<dyn ChildTurnRunner>,
    ceiling: Option<Arc<dyn ChildCeiling>>,
}

impl std::fmt::Debug for OrchestrationPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrchestrationPlugin")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for OrchestrationInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrchestrationInput").finish_non_exhaustive()
    }
}

impl OrchestrationPlugin {
    /// Register the delegation tools over `child_runner` (children run
    /// in-process through the shared driver's runner).
    #[must_use]
    pub fn new(child_runner: Arc<dyn ChildTurnRunner>) -> Self {
        Self {
            child_runner,
            ceiling: None,
        }
    }

    /// Bind the child ceiling: `task` admits children only under the
    /// policy's intersected ceiling (children never get more than
    /// their parent).
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: Arc<dyn ChildCeiling>) -> Self {
        self.ceiling = Some(ceiling);
        self
    }
}

impl Plugin for OrchestrationPlugin {
    type Config = ();
    type Input = OrchestrationInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = OrchestrationPluginError;

    fn prepare(&self, (): ()) -> Result<OrchestrationInput, std::convert::Infallible> {
        Ok(OrchestrationInput {
            child_runner: Arc::clone(&self.child_runner),
            ceiling: self.ceiling.clone(),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(
        &self,
        ctx: Context,
        input: &OrchestrationInput,
    ) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            OrchestrationPluginError(format!(
                "orchestration needs {what}; spawn its plugin first"
            ))
        };
        let registry = ctx
            .try_service::<ToolRegistrySlot>()
            .map_err(|_| missing("a tool registry"))?;
        let sessions = ctx
            .try_service::<SessionStoreSlot>()
            .map_err(|_| missing("a session store"))?;
        // The registry seam is the CONTRACT trait: whatever
        // implementation the host mounted under `prax/tool-registry`
        // receives the tools.
        let registry = Arc::clone(&registry.registry);
        let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions.store)));
        // The manager's INTERRUPT seam goes on the rendezvous under
        // `prax/subagent-manager`: the control tools resolve it from
        // here, so ownership denials come from the manager (the single
        // source of truth) and neither plugin names the other.
        let concrete_manager: Arc<SubagentManagerService> = Arc::clone(&manager);
        let interrupt: Arc<dyn prax_contract::orchestration::SubagentInterrupt> = concrete_manager;
        let _publication = ctx
            .provide(Arc::new(
                prax_contract::orchestration::SubagentManagerSlot { interrupt },
            ))
            .map_err(|error| OrchestrationPluginError(error.to_string()))?;
        let child_executor: Arc<dyn ChildExecutor> = Arc::new(InProcessExecutor::new(
            Arc::clone(&sessions.store),
            Arc::clone(&input.child_runner),
        ));
        let mut task = TaskTool::new(
            Arc::clone(&manager),
            Arc::clone(&child_executor),
            1,
            Budget::default(),
        );
        if let Some(ceiling) = &input.ceiling {
            task = task.with_ceiling(Arc::clone(ceiling));
        }
        registry
            .register(Arc::new(task))
            .map_err(|error| OrchestrationPluginError(error.to_string()))?;
        let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions.store)));
        // The workflow surface answers to the SAME child ceiling the
        // `task` tool does: a workflow's nodes are child activations,
        // and children never get more than their parent (contract §6)
        // whatever surface starts them.
        let mut engine =
            WorkflowEngine::new(runs, manager, child_executor, EngineConfig::default());
        if let Some(ceiling) = &input.ceiling {
            engine = engine.with_ceiling(Arc::clone(ceiling));
        }
        let engine = Arc::new(engine);
        registry
            .register(Arc::new(WorkflowTool::new(engine)))
            .map_err(|error| OrchestrationPluginError(error.to_string()))?;
        Ok(())
    }
}
