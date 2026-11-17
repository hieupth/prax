//! Subagent and workflow settlement shapes (contract §7).
//!
//! Union openness is a recorded decision here, not an accident of layer:
//! upstream leaves its subagent stop set open (TS declaration merging) and
//! its workflow stop set closed; Prax closes both and adds
//! [`WorkflowStop::NeedsReconciliation`].
//!
//! Handle mechanics (settle-once delivery, cancellation wiring, disposal)
//! belong to the `subagents` and `workflow` plugins; this module carries the
//! settlement vocabulary the session events commit.

use serde::{Deserialize, Serialize};

use crate::llm::ContentBlocks;

/// How a subagent run stopped. A closed set: plugins must not mint new
/// outcomes (report detail through `diagnostic` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SubagentStop {
    /// The child completed its task.
    Completed,
    /// The child was aborted before completion.
    Aborted,
    /// The child failed terminally (model/transport/infrastructure).
    Error,
    /// The child hit its token budget.
    MaxTokens,
    /// The model refused the task.
    Refusal,
}

/// How a workflow run stopped. Closed set; `NeedsReconciliation` is the
/// Prax addition over upstream's `completed | cancelled | error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum WorkflowStop {
    /// The run completed its spec.
    Completed,
    /// The run was cancelled and tore down.
    Cancelled,
    /// The run failed terminally.
    Failed,
    /// The run stopped with uncertain node effects; recovery must reconcile
    /// before any replay (§4: never invent success or repeat side effects).
    NeedsReconciliation,
}

/// The settled result of one subagent activation. Child-level failures
/// settle here (with [`SubagentStop::Error`]); only infrastructure faults
/// reject the delivery itself — the ported upstream guarantee.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentResult {
    /// The child's final output.
    pub output: ContentBlocks,
    /// Structured output, when the activation requested a schema.
    pub structured: Option<serde_json::Value>,
    /// Operator-facing diagnostic, if any.
    pub diagnostic: Option<String>,
    /// How the child stopped.
    pub stop: SubagentStop,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_result_round_trips_through_wire() {
        let result = SubagentResult {
            output: vec![crate::llm::ContentBlock::Text {
                text: "done".to_owned(),
            }],
            structured: Some(serde_json::json!({ "files": 1 })),
            diagnostic: None,
            stop: SubagentStop::Completed,
        };
        let text = serde_json::to_string(&result).expect("serializes");
        let back: SubagentResult = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, result, "wire text was {text}");
    }
}

/// What a finished CHILD turn reports back to its delegator — the two
/// fields the executor actually maps (final text + whether the step
/// budget ended it). Contract-owned so the orchestration plugin drives
/// children through an interface, never through the agent-loop plugin's
/// concrete driver (audit V-09).
#[derive(Debug, Clone, PartialEq)]
pub struct ChildTurnReport {
    /// The child's final assistant text.
    pub final_text: String,
    /// The child ended on its step budget (not a natural stop).
    pub hit_step_limit: bool,
}

/// Run one child turn to its terminal. Implemented by the agent-loop
/// plugin's driver service; orchestration consumes it via the
/// `prax/agent-driver-factory` slot.
pub trait ChildTurnRunner: Send + Sync {
    /// Drive the child turn; errors are human-readable diagnostics
    /// (the executor only ever stringifies them).
    ///
    /// # Errors
    ///
    /// The turn refused to run or died past its retry budget.
    fn run_child_turn(
        &self,
        agent: crate::id::AgentId,
        session: &crate::id::SessionId,
        task: &str,
    ) -> Result<ChildTurnReport, String>;
}
