//! The delegation surface mount: the subagent manager and the two
//! delegation tools (`tool-subagent/task`, `tool-workflow/workflow`)
//! registered into the registry the composition root owns. The
//! manager's interrupt seam travels to the control tools as a
//! constructor argument, so ownership denials come from the manager
//! (the single source of truth) and no crate names another. The
//! child-turn seam is the CONTRACT trait — the composition root hands
//! the selected driver's runner over; this crate never names the
//! agent-loop crate (audit V-09). The delegation's policy bound is the
//! SAME gate the executor resolves — handed in as a constructor
//! argument, so the wiring cannot silently miss.

use std::sync::Arc;

use prax_contract::orchestration::ChildTurnRunner;
use prax_contract::session::SessionStore;
use prax_contract::tool::{PolicyGate, ToolRegistry};

use crate::engine::{EngineConfig, WorkflowEngine};
use crate::in_process::InProcessExecutor;
use crate::manager::{Budget, SubagentManagerService};
use crate::run::WorkflowService;
use crate::subagents::ChildExecutor;
use crate::task_tool::TaskTool;
use crate::workflow_tool::WorkflowTool;

/// Failure while mounting the delegation surface (a name conflict in
/// the registry — practically impossible over a fresh boot, pinned
/// anyway).
#[derive(Debug, thiserror::Error)]
#[error("orchestration mount failed: {0}")]
pub struct OrchestrationMountError(pub String);

/// Mount the delegation surface into `registry`: the subagent manager
/// over `sessions`, its interrupt seam handed to the control tools by
/// the caller, `task` and the workflow engine — children admitted only
/// where `gate` admits them (`None` = the bare-rig shape; the
/// executor's global gate still bounds every call).
///
/// # Errors
///
/// The registry's registration refusal, verbatim.
pub fn mount(
    registry: &dyn ToolRegistry,
    sessions: Arc<dyn SessionStore>,
    child_runner: Arc<dyn ChildTurnRunner>,
    gate: Option<&Arc<dyn PolicyGate>>,
) -> Result<Arc<SubagentManagerService>, OrchestrationMountError> {
    let child_executor: Arc<dyn ChildExecutor> =
        Arc::new(InProcessExecutor::new(Arc::clone(&sessions), child_runner));
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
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
        .map_err(|error| OrchestrationMountError(error.to_string()))?;
    let runs = Arc::new(WorkflowService::new(sessions));
    let mut engine = WorkflowEngine::new(
        runs,
        Arc::clone(&manager),
        child_executor,
        EngineConfig::default(),
    );
    if let Some(gate) = &gate {
        engine = engine.with_gate(Arc::clone(gate));
    }
    let engine = Arc::new(engine);
    registry
        .register(Arc::new(WorkflowTool::new(engine)))
        .map_err(|error| OrchestrationMountError(error.to_string()))?;
    Ok(manager)
}
