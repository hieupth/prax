//! The orchestration plugin: the delegation tools behind the Cordis
//! lifecycle.
//!
//! `task` and `workflow` registration lives in this Cordis plugin, not
//! hand-mounted in the composition root: inside the boot's step order
//! it is visible to every later consumer and unrolls as a unit.
//! `prepare` seals nothing but the child-turn seam, `apply` resolves its
//! dependencies — registry, sessions, and the delegation's policy gate —
//! from the live context and registers both tools, so an apply failure
//! aborts the boot instead of leaking a half-mounted stack.

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::orchestration::ChildTurnRunner;
use prax_contract::session::SessionStoreSlot;
use prax_contract::tool::{PolicyGateService, ToolRegistrySlot};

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
/// (`tool-subagent/task`, `tool-workflow/workflow`). Applied by the
/// composition root after the manager it mounts on, inside the boot's
/// fail-closed step order: it publishes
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
}

/// Prepared input: the sealed child-turn seam. The delegation's policy
/// gate is resolved in `apply`, from the live context.
pub struct OrchestrationInput {
    child_runner: Arc<dyn ChildTurnRunner>,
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
        Self { child_runner }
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
        // The delegation's policy bound is the SAME policy gate the
        // executor resolves (`prax/policy-gate`), resolved here so the
        // composition root wires no ceiling of its own: `task` and the
        // workflow surface admit children only where the policy admits
        // them. A context with no policy mounts the tools unbounded
        // here; the executor's global gate still bounds every call.
        let gate = ctx
            .try_service::<PolicyGateService>()
            .ok()
            .map(|slot| Arc::clone(&slot.gate));
        let mut task = TaskTool::new(
            Arc::clone(&manager),
            Arc::clone(&child_executor),
            1,
            Budget::default(),
        );
        if let Some(gate) = &gate {
            task = task.with_gate(Arc::clone(gate));
        }
        registry
            .register(Arc::new(task))
            .map_err(|error| OrchestrationPluginError(error.to_string()))?;
        let runs = Arc::new(WorkflowService::new(Arc::clone(&sessions.store)));
        // The workflow surface answers to the SAME policy gate the
        // `task` tool does: a workflow's nodes are child activations,
        // and children never get more than their parent (contract §6)
        // whatever surface starts them.
        let mut engine =
            WorkflowEngine::new(runs, manager, child_executor, EngineConfig::default());
        if let Some(gate) = &gate {
            engine = engine.with_gate(Arc::clone(gate));
        }
        let engine = Arc::new(engine);
        registry
            .register(Arc::new(WorkflowTool::new(engine)))
            .map_err(|error| OrchestrationPluginError(error.to_string()))?;
        Ok(())
    }
}
