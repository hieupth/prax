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

// ---------------------------------------------------------------------------
// GROUP — ORCHESTRATION
//
// Function: the agent's children: one subagent activation
// (`ActivationId`), one workflow run (`WorkflowRunId`), and one node
// occurrence within a run (`WorkflowNodeId`), plus the settlement shapes
// the session events commit.
//
// Situation: the main agent hits a subtask worth delegating — spawn a
// subagent, or run a workflow whose branches execute in parallel. Mid-run,
// the process restarts; afterwards two branches of the same node retry.
//
// Mechanism:
// 1. Each subagent activation gets an `ActivationId` at spawn time,
//    stable across restart. Parent/child linkage is recorded in session
//    events — the log stays the single source of truth for ancestry; the
//    id itself carries no hierarchy.
// 2. Each workflow run gets a `WorkflowRunId`; each node settlement
//    records the spec's own DAG node id as `WorkflowNodeId` — any reader
//    maps a settlement back to its node without parsing prose. The same
//    logical node executed twice by a retry remains two distinct
//    settlement EVENTS: the event seq distinguishes the occurrences.
// 3. `ActivationId` and `WorkflowRunId` are random Uuids rather than
//    counters: children run in parallel, so there is no global sequence
//    to count with. `WorkflowNodeId` deliberately is not one: it NAMES
//    the node from the spec instead of minting an occurrence.
// ---------------------------------------------------------------------------

use serde::{Deserialize, Serialize};

use crate::llm::ContentBlocks;
use uuid::Uuid;

/// How a subagent run stopped. A closed set: plugins must not mint new
/// outcomes (report detail through `diagnostic` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SubagentStop {
    /// The child completed its task.
    Completed,
    /// The child was aborted before completion (paths other than a
    /// delivered interrupt — a delivered interrupt settles
    /// [`SubagentStop::Interrupted`]).
    Aborted,
    /// The child failed terminally (model/transport/infrastructure).
    Error,
    /// The child hit its token budget.
    MaxTokens,
    /// A delivered interrupt ended the child: its activation token was
    /// flipped by the owner (`SubagentInterrupt`), and the terminal
    /// records the interrupt rather than whatever the child raced back
    /// with. Additive over ledgers written before the variant existed:
    /// those still load, keeping their `Aborted` spelling.
    Interrupted,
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
    /// A node's settlement append was refused after its child ran: the
    /// effect cannot be un-run and no outcome may be invented, so no
    /// settlement is recorded for that node and the terminal names the
    /// uncertainty. Recovery must reconcile what actually ran before any
    /// replay (§4: never invent success or repeat side effects).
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

/// The per-child turn limits a delegation's budget maps onto. The
/// delegator owns the budget; the runner enforces it inside the child's
/// single turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildTurnLimits {
    /// The most `ReAct` steps the child's turn may take. Once spent, the
    /// turn ends on its step budget ([`ChildTurnReport::hit_step_limit`]
    /// set) — never past it.
    pub max_steps: u32,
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
        agent: crate::session::AgentId,
        session: &crate::session::SessionId,
        task: &str,
        limits: ChildTurnLimits,
    ) -> Result<ChildTurnReport, String>;
}

/// Identity of one subagent activation, stable across restart; ancestry is
/// recorded by the session events (contract §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ActivationId(
    /// Unique activation identity.
    pub Uuid,
);

/// What an interrupt request reported. Interrupting is idempotent: an
/// already-settled activation reports so instead of erroring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InterruptReport {
    /// The token flipped; the activation's single terminal settles
    /// [`SubagentStop::Interrupted`].
    Delivered,
    /// The activation had already settled; nothing was left to interrupt.
    AlreadySettled,
}

/// Why an interrupt refused: the activation is unknown OR the caller is
/// not its owner — ONE refusal, so probing ids confirms neither
/// existence nor ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown or foreign activation")]
pub struct InterruptRefused;

/// Interrupt one activation on the caller's behalf. Ownership and
/// delivery live in the subagent manager — the SINGLE source of truth;
/// a tool derives the caller from its context and never re-derives
/// ownership. Contract-owned so the control tools never depend on the
/// orchestration plugin (same routing as [`ChildTurnRunner`], audit
/// V-09).
pub trait SubagentInterrupt: Send + Sync {
    /// Flip the activation's token if `by` owns it. Unknown and foreign
    /// ids deny identically; an already-settled activation is an honest
    /// idempotent no-op.
    ///
    /// # Errors
    ///
    /// [`InterruptRefused`] for unknown and foreign ids (identically —
    /// no existence leak).
    fn interrupt(
        &self,
        activation: &ActivationId,
        by: &crate::session::AgentId,
    ) -> Result<InterruptReport, InterruptRefused>;
}

/// The publishable manager slot under `prax/subagent-manager` (a trait
/// object cannot carry the cordis `Service::NAME`; this newtype does).
/// The orchestration plugin publishes it over its live manager; the
/// control tools resolve the interrupt seam from it, so neither plugin
/// names the other.
pub struct SubagentManagerSlot {
    /// The manager's interrupt seam.
    pub interrupt: std::sync::Arc<dyn SubagentInterrupt>,
}

impl std::fmt::Debug for SubagentManagerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentManagerSlot")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for SubagentManagerSlot {
    const NAME: &'static str = <crate::service::SubagentManager as cordis_core::Service>::NAME;
}

/// Identity of one workflow run, stable across restart (contract §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkflowRunId(
    /// Unique run identity.
    pub Uuid,
);

/// Identity of one node settlement inside a workflow run (contract §7):
/// the DAG node id from the frozen spec, so a reader maps a
/// `workflow/node-settled` event back to its node without parsing
/// `detail`. Serde note: logs written by older builds stored a uuid
/// string here; a uuid string deserializes into the `String` field
/// unchanged, so old logs still load.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkflowNodeId(
    /// The DAG node id this settlement belongs to.
    pub String,
);
