//! The `task` tool — delegate to a child agent.
//!
//! # What this module is
//!
//! Part of the `prax-orchestration` crate: the model-facing delegation
//! tool. Calling `task` with a prompt opens one activation through the
//! subagent manager and returns the child's final output as the tool
//! result. The correlation is exact: `ToolCallId ↔ ActivationId` — the
//! activation is created once per call, retries must reuse their
//! tool-call id (the executor's snapshot rules already enforce
//! idempotency at that layer).
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-orchestration
//! cargo clippy -p prax-orchestration --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use crate::manager::{ActivationRequest, Budget, SubagentManagerService};
use crate::subagents::ChildExecutor;
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::{
    ChildCeiling, GateVerdict, NamespacedName, Provenance, ToolContext, ToolOutcome,
};
use prax_contract::tool::{ToolDefinition, ToolImpl};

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

/// The tool's own namespaced name — THE delegation name every child
/// ceiling verdict is computed for, whatever surface starts the child
/// (the workflow engine admits its node delegations under this same
/// name, so children never get more than their parent).
pub(crate) fn task_name() -> NamespacedName {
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
                    "model": { "type": "object" },
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                    },
                },
                "required": ["prompt"],
            }),
        )
        // No explicit scheduling: the executor's default is `Parallel`,
        // so a multi-call batch runs its delegations on separate worker
        // threads — subagents are independent by construction, and
        // `Exclusive` would serialize them behind their own barriers.
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let Some(prompt) = arguments.get("prompt").and_then(|value| value.as_str()) else {
            return Some(invalid("the `task` tool requires a `prompt` string"));
        };
        // Per-child overrides, parsed at the argument boundary — a
        // malformed one refuses the delegation instead of silently
        // running the child on a configuration the delegator believes it
        // requested.
        let route = match arguments.get("model") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => {
                match serde_json::from_value::<prax_contract::llm::ModelRoute>(value.clone()) {
                    Ok(route) => Some(route),
                    Err(_) => {
                        return Some(invalid("`model` must be a {provider, model} route object"));
                    }
                }
            }
        };
        let allowed_tools = match arguments.get("allowed_tools") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
                Ok(tools) => Some(tools),
                Err(_) => {
                    return Some(invalid(
                        "`allowed_tools` must be an array of tool-name strings",
                    ));
                }
            },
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
            route,
            allowed_tools,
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
