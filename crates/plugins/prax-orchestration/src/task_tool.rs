//! prax-tool-subagent — the `task` tool: delegate to a child agent.
//!
//! # What this crate is
//!
//! The model-facing delegation tool. Calling `task` with a prompt opens
//! one activation through the subagent manager and returns the child's
//! final output as the tool result. The correlation is exact:
//! `ToolCallId ↔ ActivationId` — the activation is created once per
//! call, retries must reuse their tool-call id (the executor's snapshot
//! rules already enforce idempotency at that layer).
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-subagent
//! cargo clippy -p prax-tool-subagent --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use crate::manager::{ActivationRequest, Budget, SubagentManagerService};
use crate::subagents::ChildExecutor;
use cordis_core::{Context, Plugin};
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::{
    ChildCeiling, GateVerdict, NamespacedName, Provenance, Scheduling, ToolContext, ToolOutcome,
};
use prax_contract::tool::{ToolDefinition, ToolImpl, ToolRegistrySlot};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-subagent plugin failed: {0}")]
pub struct ToolSubagentPluginError(pub String);

/// The `task` tool.
pub struct TaskTool {
    manager: Arc<SubagentManagerService>,
    executor: Arc<dyn ChildExecutor>,
    depth: u32,
    budget: Budget,
    /// The child ceiling bound by the host that composed the policy.
    /// Without it the tool admits no per-delegation ceiling; the
    /// executor's global gate still bounds every dispatched call.
    ceiling: Option<Arc<dyn ChildCeiling>>,
}

impl std::fmt::Debug for TaskTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskTool").finish_non_exhaustive()
    }
}

/// The tool's own namespaced name (the delegation the ceiling verdicts
/// are computed for).
fn task_name() -> NamespacedName {
    NamespacedName {
        namespace: "tool-subagent".to_owned(),
        name: "task".to_owned(),
    }
}

impl TaskTool {
    /// Build over the manager and the child executor.
    #[must_use]
    pub fn new(
        manager: Arc<SubagentManagerService>,
        executor: Arc<dyn ChildExecutor>,
        depth: u32,
        budget: Budget,
    ) -> Self {
        Self {
            manager,
            executor,
            depth,
            budget,
            ceiling: None,
        }
    }

    /// Bind the child ceiling: the delegation is admitted only under
    /// the policy's intersected ceiling (children never get more than
    /// their parent).
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: Arc<dyn ChildCeiling>) -> Self {
        self.ceiling = Some(ceiling);
        self
    }
}

impl ToolImpl for TaskTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            task_name(),
            "Delegate a self-contained task to a fresh child agent and get its final answer",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                },
                "required": ["prompt"],
            }),
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let Some(prompt) = arguments.get("prompt").and_then(|value| value.as_str()) else {
            return Some(invalid("the `task` tool requires a `prompt` string"));
        };
        // Children never get more than their parent (contract §6): the
        // child turn is admitted only under the ceiling the policy
        // intersects from the parent's and the child's own decisions.
        if let Some(ceiling) = self.ceiling.as_ref()
            && let GateVerdict::Deny { reason } = ceiling.ceiling(&task_name())
        {
            return Some(ToolOutcome::Failed {
                error: Error::Forbidden {
                    scope: prax_contract::error::Scope(reason.clone()),
                },
                content: vec![ContentBlock::Text {
                    text: format!("forbidden: {reason}"),
                }],
            });
        }
        let request = ActivationRequest {
            // The REAL parent agent from the call context: a fresh random
            // id here orphaned every durable delegation event from its
            // actual caller (and defeated the manager's per-parent
            // concurrency cap).
            parent: AgentId(ctx.agent.0),
            parent_session: SessionId(ctx.session.0),
            task: prompt.to_owned(),
            depth: self.depth,
            budget: self.budget,
        };
        match self.manager.start(&request, self.executor.as_ref()) {
            Ok(outcome) => Some(ToolOutcome::Succeeded {
                value: serde_json::json!({
                    "activation": outcome.activation.0,
                    "stop": format!("{:?}", outcome.stop),
                }),
                content: vec![ContentBlock::Text {
                    text: outcome.output,
                }],
                provenance: Provenance {
                    provider: "tool-subagent".to_owned(),
                    operation: None,
                    policy: None,
                },
            }),
            Err(error) => {
                // The refusal's class, not just the fact that something
                // failed: nothing here is "your arguments were wrong".
                // A refused ledger append is OUR breakage (`Internal`);
                // contention with committed state — the concurrency cap,
                // the depth ceiling, an activation that already settled
                // — is a retryable-contention fact (`Conflict`).
                let classified = match &error {
                    crate::manager::SubagentError::Session(_) => Error::Internal {
                        cause: Arc::new(error.clone()),
                    },
                    crate::manager::SubagentError::ConcurrencyCap { .. }
                    | crate::manager::SubagentError::DepthCeiling { .. }
                    | crate::manager::SubagentError::StepBudgetExhausted
                    | crate::manager::SubagentError::UnknownActivation => Error::Conflict {
                        reason: prax_contract::error::SafeString(error.to_string()),
                    },
                };
                Some(ToolOutcome::Failed {
                    error: classified,
                    content: vec![ContentBlock::Text {
                        text: error.to_string(),
                    }],
                })
            }
        }
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid("`task` runs through the executor with a session context")
    }
}

fn invalid(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::InvalidInput {
            detail: prax_contract::error::SafeString(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

/// Cordis plugin registering the `task` tool. Resolve after `tools` and
/// the subagents manager (with its executor installed).
impl std::fmt::Debug for ToolSubagentPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolSubagentPlugin")
            .field("depth", &self.depth)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

/// Cordis plugin registering the `task` tool over the manager.
pub struct ToolSubagentPlugin {
    manager: Arc<SubagentManagerService>,
    executor: Arc<dyn ChildExecutor>,
    depth: u32,
    budget: Budget,
}

impl Clone for ToolSubagentPlugin {
    fn clone(&self) -> Self {
        Self {
            manager: Arc::clone(&self.manager),
            executor: Arc::clone(&self.executor),
            depth: self.depth,
            budget: self.budget,
        }
    }
}

impl ToolSubagentPlugin {
    /// Register `task` at the given delegation depth and budget.
    #[must_use]
    pub fn new(
        manager: Arc<SubagentManagerService>,
        executor: Arc<dyn ChildExecutor>,
        depth: u32,
        budget: Budget,
    ) -> Self {
        Self {
            manager,
            executor,
            depth,
            budget,
        }
    }
}

impl Plugin for ToolSubagentPlugin {
    type Config = ();
    type Input = Arc<TaskTool>;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolSubagentPluginError;

    fn prepare(&self, (): ()) -> Result<Arc<TaskTool>, std::convert::Infallible> {
        Ok(Arc::new(TaskTool::new(
            Arc::clone(&self.manager),
            Arc::clone(&self.executor),
            self.depth,
            self.budget,
        )))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &Arc<TaskTool>) -> Result<(), Self::ApplyError> {
        let registry = ctx.try_service::<ToolRegistrySlot>().map_err(|error| {
            ToolSubagentPluginError(format!(
                "task registers into the tool registry; spawn `tools` first: {error}"
            ))
        })?;
        let concrete: Arc<TaskTool> = Arc::clone(input);
        let tool: Arc<dyn ToolImpl> = concrete;
        registry
            .registry
            .register(tool)
            .map_err(|error| ToolSubagentPluginError(error.to_string()))?;
        Ok(())
    }
}
