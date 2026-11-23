//! prax-tool-workflow — the `workflow` tool: run a DAG from chat.
//!
//! # What this crate is
//!
//! The model-facing workflow tool. Calling `workflow` with a JSON DAG
//! executes it through the selected engine and returns the terminal +
//! per-node outcomes. When no engine is mounted the tool is **omitted
//! from the snapshot** (registry-level: this plugin simply fails to
//! register, and the loop's frozen snapshot never advertises it) —
//! `Unavailable` is for runtime engine absence, not for silent absence
//! of the capability.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-tool-workflow
//! cargo clippy -p prax-tool-workflow --all-targets -- -D warnings
//! ```

use std::sync::Arc;

use crate::dag::WorkflowSpec;
use cordis_core::{Context, Plugin};
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::orchestration::{WorkflowRunId, WorkflowStop};
use prax_contract::session::AgentId;
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolContext, ToolOutcome};
use prax_contract::tool::{ToolDefinition, ToolImpl, ToolRegistrySlot};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("tool-workflow plugin failed: {0}")]
pub struct ToolWorkflowPluginError(pub String);

/// The `workflow` tool.
pub struct WorkflowTool {
    engine: Arc<crate::engine::WorkflowEngine>,
}

impl std::fmt::Debug for WorkflowTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowTool").finish_non_exhaustive()
    }
}

impl WorkflowTool {
    /// Build over the selected engine.
    #[must_use]
    pub fn new(engine: Arc<crate::engine::WorkflowEngine>) -> Self {
        Self { engine }
    }
}

impl ToolImpl for WorkflowTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "tool-workflow".to_owned(),
                name: "workflow".to_owned(),
            },
            "Run a declarative workflow DAG (nodes with dependencies; each node is a child-agent task)",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "spec": {
                        "type": "object",
                        "properties": {
                            "nodes": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "id": { "type": "string" },
                                        "task": { "type": "string" },
                                        "depends_on": { "type": "array", "items": { "type": "string" } },
                                    },
                                    "required": ["id", "task"],
                                },
                            },
                        },
                        "required": ["nodes"],
                    },
                    "resume": {
                        "type": "string",
                        "description": "Resume an interrupted run by its run id instead of starting a new one. Requires the SAME `spec` the run started with (a different spec is refused).",
                    },
                },
                "required": ["spec"],
            }),
        )
        .with_scheduling(Scheduling::Exclusive)
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let Some(spec_value) = arguments.get("spec") else {
            return Some(invalid("the `workflow` tool requires a `spec` object"));
        };
        let spec = match WorkflowSpec::from_value(spec_value) {
            Ok(spec) => spec,
            Err(error) => return Some(invalid(&format!("invalid workflow spec: {error}"))),
        };
        // `resume` routes to an interrupted run; absent, a fresh run
        // starts. The schema is honest: a resume REQUIRES a run id.
        let resume: Option<WorkflowRunId> = match arguments.get("resume") {
            None => None,
            Some(value) => {
                let Some(id) = value.as_str() else {
                    return Some(invalid("`resume` must be a workflow run id string (uuid)"));
                };
                match uuid::Uuid::parse_str(id) {
                    Ok(parsed) => Some(WorkflowRunId(parsed)),
                    Err(_) => {
                        return Some(invalid(&format!("`resume` is not a workflow run id: {id}")));
                    }
                }
            }
        };
        // The REAL parent agent from the call context: the run's lineage
        // events must attribute to the caller, not to a throwaway id.
        let parent = AgentId(ctx.agent.0);
        let settled = match resume {
            Some(run) => self.engine.resume(&parent, &ctx.session, &spec, &run),
            None => self.engine.execute(&parent, &ctx.session, &spec),
        };
        match settled {
            Ok(stop) => {
                let text = match stop {
                    WorkflowStop::Completed => {
                        "workflow completed: every node settled successfully"
                    }
                    WorkflowStop::Failed => "workflow failed: a node settled failed",
                    WorkflowStop::Cancelled => "workflow cancelled",
                    WorkflowStop::NeedsReconciliation => {
                        "workflow stopped with uncertain node effects; reconcile before retry"
                    }
                    _ => "workflow settled",
                };
                Some(ToolOutcome::Succeeded {
                    value: serde_json::json!({ "stop": format!("{stop:?}") }),
                    content: vec![ContentBlock::Text {
                        text: text.to_owned(),
                    }],
                    provenance: Provenance {
                        provider: "tool-workflow".to_owned(),
                        operation: None,
                        policy: None,
                    },
                })
            }
            Err(error) => {
                // The refusal's class, not just the fact that something
                // failed: a lifecycle refusal (digest conflict,
                // already-settled, unknown run) is a CONFLICT with the
                // run's committed ledger state — the engine and its
                // store were healthy, so `Unavailable` would send the
                // model chasing a service that never went away. Only a
                // ledger-path failure keeps `Unavailable` (the store is
                // genuinely unreachable then).
                let classified = match &error {
                    crate::engine::EngineError::Refused(reason) => Error::Conflict {
                        reason: prax_contract::error::SafeString(reason.clone()),
                    },
                    crate::engine::EngineError::Run(_) => Error::Unavailable {
                        service: std::borrow::Cow::Borrowed("prax/workflow-engine"),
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
        invalid("`workflow` runs through the executor with a session context")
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

/// Cordis plugin registering the `workflow` tool over the selected
/// engine. Resolve after `tools` and the engine stack.
#[derive(Debug, Clone)]
pub struct ToolWorkflowPlugin {
    engine: Arc<crate::engine::WorkflowEngine>,
}

/// Prepared input: the sealed tool.
pub struct ToolWorkflowInput {
    tool: Arc<WorkflowTool>,
}

impl std::fmt::Debug for ToolWorkflowInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolWorkflowInput").finish_non_exhaustive()
    }
}

impl ToolWorkflowPlugin {
    /// Register the tool over `engine`.
    #[must_use]
    pub fn new(engine: Arc<crate::engine::WorkflowEngine>) -> Self {
        Self { engine }
    }
}

impl Plugin for ToolWorkflowPlugin {
    type Config = ();
    type Input = ToolWorkflowInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = ToolWorkflowPluginError;

    fn prepare(&self, (): ()) -> Result<ToolWorkflowInput, std::convert::Infallible> {
        Ok(ToolWorkflowInput {
            tool: Arc::new(WorkflowTool::new(Arc::clone(&self.engine))),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; registration is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ToolWorkflowInput) -> Result<(), Self::ApplyError> {
        let registry = ctx.try_service::<ToolRegistrySlot>().map_err(|error| {
            ToolWorkflowPluginError(format!(
                "workflow registers into the tool registry; spawn `tools` first: {error}"
            ))
        })?;
        let concrete: Arc<WorkflowTool> = Arc::clone(&input.tool);
        let tool: Arc<dyn ToolImpl> = concrete;
        registry
            .registry
            .register(tool)
            .map_err(|error| ToolWorkflowPluginError(error.to_string()))?;
        Ok(())
    }
}
