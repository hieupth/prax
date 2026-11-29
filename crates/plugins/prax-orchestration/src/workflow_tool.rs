//! The `workflow` tool — run a DAG from chat.
//!
//! # What this module is
//!
//! Part of the `prax-orchestration` crate: the model-facing workflow
//! tool. Calling `workflow` with a JSON DAG executes it through the
//! selected engine and returns the terminal + per-node outcomes + the
//! RUN ID — on every outcome, success and failure alike, because the
//! run id is the only key a resume accepts and a crashed run that
//! never surfaced its id is unrecoverable. When no engine is mounted
//! the tool is **omitted from the snapshot** (registry-level: the
//! orchestration plugin fails to register it, and the loop's frozen
//! snapshot never advertises it) — `Unavailable` is for runtime engine
//! absence, not for silent absence of the capability.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-orchestration
//! cargo clippy -p prax-orchestration --all-targets -- -D warnings
//! ```

use std::fmt::Write as _;
use std::sync::Arc;

use crate::dag::WorkflowSpec;
use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::orchestration::{WorkflowRunId, WorkflowStop};
use prax_contract::session::AgentId;
use prax_contract::tool::{NamespacedName, Provenance, Scheduling, ToolContext, ToolOutcome};
use prax_contract::tool::{ToolDefinition, ToolImpl};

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
            "Run a declarative workflow DAG (nodes with dependencies; each node is a child-agent task). Every result names the workflow run id — pass it to `resume` to continue an interrupted run",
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
                        "description": "Resume an interrupted run by its run id instead of starting a new one. The run id is present in EVERY `workflow` result (`run` field on success; named in the failure text), so a crashed or failed run is always resumable. Requires the SAME `spec` the run started with (a different spec is refused).",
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
        let requested = resume.clone();
        let settled = match resume {
            Some(run) => self.engine.resume(&parent, &ctx.session, &spec, &run),
            None => self.engine.execute(&parent, &ctx.session, &spec),
        };
        match settled {
            Ok(outcome) => {
                // One honest label per terminal. `WorkflowStop` is
                // `#[non_exhaustive]`, so a future variant must reach
                // the model as what it IS — never flattened into a
                // generic "workflow settled" that hides a
                // NeedsReconciliation from the caller who must
                // reconcile before any replay.
                let text = match outcome.stop {
                    WorkflowStop::Completed => {
                        "workflow completed: every node settled successfully".to_owned()
                    }
                    WorkflowStop::Failed => "workflow failed: a node settled failed".to_owned(),
                    WorkflowStop::Cancelled => "workflow cancelled".to_owned(),
                    WorkflowStop::NeedsReconciliation => {
                        "workflow stopped with uncertain node effects; reconcile before retry"
                            .to_owned()
                    }
                    other => format!("workflow stopped: {other:?}"),
                };
                // The run id rides EVERY result — the resume key must
                // never be something the model has to guess at — and
                // the per-node outcomes tell the model what actually
                // ran (the crate doc promises them; the ledger events
                // carry them).
                let mut content = format!("{text} (run {})", outcome.run.0);
                for node in &outcome.nodes {
                    let _ = write!(content, "\nnode {}: {:?}", node.node, node.outcome);
                    if let Some(detail) = &node.detail {
                        let _ = write!(content, " — {detail}");
                    }
                }
                Some(ToolOutcome::Succeeded {
                    value: serde_json::json!({
                        "run": outcome.run.0.to_string(),
                        "stop": format!("{:?}", outcome.stop),
                        "nodes": outcome.nodes.iter().map(|node| serde_json::json!({
                            "node": node.node,
                            "outcome": format!("{:?}", node.outcome),
                            "detail": node.detail,
                        })).collect::<Vec<_>>(),
                    }),
                    content: vec![ContentBlock::Text { text: content }],
                    provenance: Provenance {
                        provider: "tool-workflow".to_owned(),
                        operation: None,
                        policy: None,
                    },
                })
            }
            Err(error) => {
                // The run id, when one exists: an engine error that
                // belongs to an OPENED run names it (a crashed run the
                // model can resume), and a resume refusal echoes the
                // id the caller asked about.
                let run_id = match (&error, requested.as_ref()) {
                    (crate::engine::EngineError::Run { run: Some(run), .. }, _)
                    | (_, Some(run)) => Some(run.clone()),
                    _ => None,
                };
                // The refusal's class, not just the fact that something
                // failed: a lifecycle refusal (digest conflict,
                // already-settled, unknown run) is a CONFLICT with the
                // run's committed ledger state — the engine and its
                // store were healthy, so `Unavailable` would send the
                // model chasing a service that never went away. A
                // policy-denied delegation is the policy's `Forbidden`,
                // exactly as the `task` tool reports it. A boot-time
                // misconfiguration is OUR breakage (`Internal`). Only a
                // ledger-path failure keeps `Unavailable` (the store is
                // genuinely unreachable then).
                let classified = match &error {
                    crate::engine::EngineError::Refused(reason) => Error::Conflict {
                        reason: prax_contract::error::SafeString(reason.clone()),
                    },
                    crate::engine::EngineError::Policy(reason) => Error::Forbidden {
                        scope: prax_contract::error::Scope(reason.clone()),
                    },
                    crate::engine::EngineError::Config(_) => Error::Internal {
                        cause: Arc::new(error.clone()),
                    },
                    crate::engine::EngineError::Run { .. } => Error::Unavailable {
                        service: std::borrow::Cow::Borrowed("prax/workflow-engine"),
                    },
                };
                let content = match &run_id {
                    Some(run) => format!("workflow run {} could not settle: {error}", run.0),
                    None => error.to_string(),
                };
                Some(ToolOutcome::Failed {
                    error: classified,
                    content: vec![ContentBlock::Text { text: content }],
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
