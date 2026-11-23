//! Canonical session event contract (contract §4).
//!
//! [`SessionStore`][crate::service::SessionStore] is the sole owner of ordered facts
//! and their model-facing projection. The shapes here make the rules
//! structural:
//!
//! - version lives once in the [`SessionHeader`], outside the log;
//! - `seq` is assigned by contiguity (an accepted event's seq equals the log
//!   length before it), so accepted batches have no gaps;
//! - surface metadata exists only on message-carrying variants — structural
//!   where upstream enforces "five event types only" with runtime checks;
//! - an unknown event variant exists only at the deserialization boundary and
//!   refuses reconstruction unless it is marked ignorable.
//!
//! The session plugin owns append validation and commit; this module is data
//! and vocabulary only.

// ---------------------------------------------------------------------------
// GROUP — SESSION & CONVERSATION TIMELINE
//
// Function: the hierarchy of the durable conversation: agent → session
// log → gap-free event cursor; inside each turn → step → model attempt;
// the external-effect ledger (`OperationId`); compaction included as just
// another event plus the `Summarizer` seam that produces its summaries.
//
// Situation: the command starts a turn; events begin flowing into the
// durable log. Later the process crashes and restarts, and the frontend
// reconnects asking "what did I miss?"
//
// Mechanism:
// 1. `AgentId` names the loop's driver; `SessionId` names its one
//    append-only log. The two are deliberately distinct — an agent is not
//    its session.
// 2. Every committed event takes `SessionSeq` = the log length before it
//    (0, 1, 2, ... — gap-free by construction). A reconnect replays
//    "everything after cursor N"; because seq has no holes, that replay
//    is provably complete.
// 3. Inside the log: one `TurnId` per user-request→answer cycle, one
//    `StepId` per think/act step within it, one `AttemptId` per model
//    call within a step — a retry inside a step gets its own AttemptId.
// 4. Every intent to cause an external effect enters the ledger with an
//    `OperationId` — minted before dispatch, durable across restarts,
//    never reused for a different payload. After a crash, an operation
//    without a receipt is reported as `EffectStatus::UnknownEffect`
//    (error module) — recorded as a fact, never guessed away.
// 5. When the log grows too large, `CompactionId` marks a compaction
//    event: the log is never rewritten — the summary (produced through
//    the `Summarizer` seam below) is appended.
//
// All identities here are replay-stable: after the restart, every id
// names exactly what it named before, so the whole conversation replays.
// ---------------------------------------------------------------------------

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::approval::ApprovalId;
use crate::auth::PrincipalId;
use crate::orchestration::{ActivationId, WorkflowNodeId, WorkflowRunId};
use uuid::Uuid;

/// Milliseconds since the Unix epoch, as committed with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp(
    /// Epoch milliseconds.
    pub u64,
);

/// Format version of the session log schema (contract §4: payload schemas are
/// versioned before implementation; this constant is the single bump point).
pub const SESSION_FORMAT_VERSION: u32 = 1;

/// Header of one session log: identity and format, kept outside the event
/// log on purpose (upstream `SessionHeader`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeader {
    /// Format version of this log's schema.
    pub version: u32,
    /// Identity of the session this log belongs to.
    pub id: SessionId,
    /// When the session was created.
    pub created_at: Timestamp,
    /// Parent session, for subagent lineage (contract §7).
    pub parent_session: Option<SessionId>,
}

/// Surface projection instruction carried by message events only
/// (contract §4). Replays derive the model-visible surface from the log; a
/// `Replace` op rewrites a committed span instead of appending to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SurfaceOp {
    /// Append this message to the model-visible surface.
    Append,
    /// Replace the committed span `[start_seq, end_seq]` on the surface.
    Replace {
        /// First replaced event.
        start_seq: SessionSeq,
        /// Last replaced event (inclusive).
        end_seq: SessionSeq,
    },
}

/// Surface intent of an `assistant/message` event. Assistant messages are
/// never derived from other events, so this type carries no source
/// references — the invariant is structural.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantSurface {
    /// What happens to the model-visible surface.
    pub op: SurfaceOp,
}

/// Surface intent of user/system/tool-result messages, which may cite the
/// committed events they derive from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedSurface {
    /// What happens to the model-visible surface.
    pub op: SurfaceOp,
    /// Committed events this surface entry derives from; may be empty.
    pub source_event_seqs: Vec<SessionSeq>,
}

/// Why a turn ended (upstream `TurnEndReasonMap`; `forked` is kept because
/// context fork is an explicit mode, contract §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TurnEndReason {
    /// The driver finished the turn normally.
    Completed,
    /// An abort was requested; carries the cancellation cause.
    Aborted {
        /// Why the turn was aborted.
        cause: crate::error::CancelCause,
    },
    /// The turn could not admit a step (rejected pre-step).
    Blocked,
    /// The model/provider failed terminally for this turn.
    Error {
        /// Provider failure details.
        failure: crate::llm::LlmFailure,
    },
    /// The model hit the token budget.
    MaxTokens,
    /// The turn was interrupted (operator or reconnect semantics).
    Interrupted,
    /// The session was forked from this point.
    Forked,
}

/// One entry of the Prax external-effect ledger (contract §4). Upstream has
/// no counterpart; the tags are Prax TARGET, not claims of parity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum OperationEvent {
    /// An external-effect intent was recorded before dispatch.
    Intent {
        /// The operation this intent mints.
        operation: OperationId,
        /// Hash of the serialized input, binding the intent to a payload.
        input_hash: String,
        /// The principal whose authority the effect uses.
        actor: PrincipalId,
        /// The policy decision that admitted the effect.
        policy: crate::error::PolicyRef,
        /// Parent agent and session the effect belongs to.
        parent: (AgentId, SessionId),
    },
    /// The effect was dispatched.
    Dispatched {
        /// The dispatched operation.
        operation: OperationId,
    },
    /// The effect settled with the given status.
    Settled {
        /// The settled operation.
        operation: OperationId,
        /// How it settled.
        status: crate::error::EffectStatus,
    },
}

/// One approval record (contract §6): a request bound to an exact operation,
/// decided at most once by a permitted human/client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ApprovalEvent {
    /// An approval was requested.
    Requested {
        /// The approval identity.
        approval: ApprovalId,
        /// Hash of the exact operation being approved.
        operation_hash: String,
        /// The principal whose request needs a decision.
        principal: PrincipalId,
        /// Scope of the requested authority.
        scope: crate::error::Scope,
        /// When the request expires; expiry means deny.
        expires_at: Timestamp,
    },
    /// A decision was recorded (at most one per request).
    Decided {
        /// The decided approval.
        approval: ApprovalId,
        /// The decision outcome.
        outcome: ApprovalOutcome,
    },
}

/// Outcome of one approval decision. Upstream uses
/// `allowed-once | rejected | cancelled | unavailable`; Prax keeps the same
/// closed set with Rust names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ApprovalOutcome {
    /// Permit this exact operation once.
    AllowedOnce,
    /// A permitted decider rejected it.
    Rejected,
    /// The request was withdrawn before a decision.
    Cancelled,
    /// No decider was available; treated as deny.
    Unavailable,
}

/// Subagent lineage records (contract §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SubagentEvent {
    /// A child activation started.
    Activated {
        /// The activation identity.
        activation: ActivationId,
        /// Parent agent.
        parent: AgentId,
        /// Child agent and session.
        child: (AgentId, SessionId),
    },
    /// A child activation settled.
    Settled {
        /// The activation identity.
        activation: ActivationId,
        /// How the child stopped.
        stop: crate::orchestration::SubagentStop,
    },
}

/// Workflow lineage records (contract §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum WorkflowEvent {
    /// A run started.
    Started {
        /// The run identity.
        run: WorkflowRunId,
        /// Parent agent.
        parent: AgentId,
        /// Hash of the frozen spec.
        spec_hash: String,
    },
    /// One node settled.
    NodeSettled {
        /// The run identity.
        run: WorkflowRunId,
        /// The node that settled.
        node: WorkflowNodeId,
        /// How the node settled.
        outcome: WorkflowNodeOutcome,
        /// Why a non-completed settlement happened (the child's error
        /// text or stop reason) — the reason only; the DAG node id
        /// travels in `node`. `None` (or absent, on logs written before
        /// the field existed) for plain completions.
        #[serde(default)]
        detail: Option<String>,
    },
    /// The run settled.
    Settled {
        /// The run identity.
        run: WorkflowRunId,
        /// How the run stopped.
        stop: crate::orchestration::WorkflowStop,
    },
}

/// How one workflow node settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum WorkflowNodeOutcome {
    /// The node completed.
    Completed,
    /// The node failed.
    Failed,
    /// The node was cancelled.
    Cancelled,
}

impl From<OperationEvent> for SessionEventData {
    fn from(event: OperationEvent) -> Self {
        Self::Operation(event)
    }
}

impl From<ApprovalEvent> for SessionEventData {
    fn from(event: ApprovalEvent) -> Self {
        Self::Approval(event)
    }
}

impl From<SubagentEvent> for SessionEventData {
    fn from(event: SubagentEvent) -> Self {
        Self::Subagent(event)
    }
}

impl From<WorkflowEvent> for SessionEventData {
    fn from(event: WorkflowEvent) -> Self {
        Self::Workflow(event)
    }
}

/// One committed session event: envelope plus typed data. Assignment rules
/// live with the session plugin (contiguity, batch validation, reentrancy
/// refusal); this type carries the result of a successful commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEvent {
    /// Committed ordinal of this event within the session.
    pub seq: SessionSeq,
    /// When the event was committed.
    pub time: Timestamp,
    /// Typed event data.
    pub data: SessionEventData,
}

/// Typed session event data. The wire tags are the §4 table; the Rust
/// serialization is Rust-canonical and the session plugin applies the §4
/// tags at the wire boundary (payload schema versioning is an outstanding
/// §9 decision).
/// # Examples
///
/// An unknown-but-ignorable event survives the wire, so a newer plugin can
/// write records an older reader still replays safely (refusing, never
/// silently dropping, when `ignorable` is false):
///
/// ```
/// use prax_contract::session::{SessionEvent, SessionEventData};
///
/// let wire = r#"{"seq":3,"time":0,"data":{"Unknown":{"tag":"plugin/telemetry","payload":{"v":1},"ignorable":true}}}"#;
/// let event: SessionEvent = serde_json::from_str(wire).expect("unknown events deserialize");
/// assert!(matches!(
///     event.data,
///     SessionEventData::Unknown { ref tag, ignorable: true, .. } if tag == "plugin/telemetry"
/// ));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SessionEventData {
    /// A turn started.
    TurnStart {
        /// The turn that started.
        turn: TurnId,
    },
    /// A turn ended.
    TurnEnd {
        /// The turn that ended.
        turn: TurnId,
        /// Why it ended.
        reason: TurnEndReason,
    },
    /// A step started.
    StepStart {
        /// Owning turn.
        turn: TurnId,
        /// The step that started.
        step: StepId,
    },
    /// A step ended.
    StepEnd {
        /// Owning turn.
        turn: TurnId,
        /// The step that ended.
        step: StepId,
    },
    /// A user message entered the committed surface.
    UserMessage {
        /// Message content blocks.
        message: crate::llm::RequestMessage,
        /// Surface projection instruction.
        surface: DerivedSurface,
    },
    /// A system message entered the committed surface.
    SystemMessage {
        /// Message text.
        message: String,
        /// Surface projection instruction.
        surface: DerivedSurface,
    },
    /// A complete assistant attempt became model-visible history (contract
    /// §4: committed only after a complete attempt).
    AssistantMessage {
        /// Owning turn.
        turn: TurnId,
        /// Owning step.
        step: StepId,
        /// The attempt that produced it.
        attempt: AttemptId,
        /// Assembled message content.
        content: crate::llm::ContentBlocks,
        /// Token usage of the attempt, if reported.
        usage: Option<crate::llm::TokenUsage>,
        /// Surface projection instruction (never cites source events).
        surface: AssistantSurface,
    },
    /// A failed/cancelled/incomplete attempt settled without becoming
    /// user-visible model history.
    AssistantAttempt {
        /// Owning turn.
        turn: TurnId,
        /// Owning step.
        step: StepId,
        /// The attempt that settled.
        attempt: AttemptId,
    },
    /// A model tool call was recorded at dispatch start.
    ToolCall {
        /// Owning turn.
        turn: TurnId,
        /// Owning step.
        step: StepId,
        /// The model's call id.
        call: crate::tool::ToolCallId,
        /// Namespaced tool name.
        name: String,
        /// Raw model arguments (validated before execution, §3).
        arguments: String,
    },
    /// A tool call settled: one final result per call.
    ToolResult {
        /// Owning turn.
        turn: TurnId,
        /// Owning step.
        step: StepId,
        /// The call being settled.
        call: crate::tool::ToolCallId,
        /// How it settled.
        outcome: crate::tool::ToolOutcome,
        /// Surface projection instruction.
        surface: DerivedSurface,
    },
    /// Compaction marker: the model-visible surface is now the summary
    /// plus events after `through_seq`. The log is never rewritten.
    Compaction {
        /// The compaction identity.
        compaction: crate::session::CompactionId,
        /// Everything at or before this seq is summarized.
        through_seq: SessionSeq,
        /// The structured summary.
        summary: String,
    },
    /// Prax external-effect ledger entry.
    Operation(OperationEvent),
    /// Approval request/decision record.
    Approval(ApprovalEvent),
    /// Subagent lineage record.
    Subagent(SubagentEvent),
    /// Workflow lineage record.
    Workflow(WorkflowEvent),
    /// An event this build does not know. Reconstruction must refuse unless
    /// `ignorable` is set (upstream refusal rule, ported).
    Unknown {
        /// The unrecognized wire tag.
        tag: String,
        /// The unrecognized payload, stored losslessly.
        payload: serde_json::Value,
        /// Whether a reader may skip this event instead of refusing.
        ignorable: bool,
        /// The line's `surface` envelope key, when the unknown event was a
        /// message-carrying variant for its writer. Raw JSON: this build
        /// cannot type a variant it does not know. Absent (`None`) on
        /// events reconstructed from lines that carry no surface.
        #[serde(default)]
        surface: Option<serde_json::Value>,
    },
}

/// Canonical wire tags of the §4 event table. The session plugin writes
/// these tags at the wire boundary; the tags are TARGET and versioned with
/// [`SESSION_FORMAT_VERSION`].
pub mod tags {

    /// `turn/start`.
    pub const TURN_START: &str = "turn/start";
    /// `turn/end`.
    pub const TURN_END: &str = "turn/end";
    /// `step/start`.
    pub const STEP_START: &str = "step/start";
    /// `step/end`.
    pub const STEP_END: &str = "step/end";
    /// `user/message`.
    pub const USER_MESSAGE: &str = "user/message";
    /// `system/message`.
    pub const SYSTEM_MESSAGE: &str = "system/message";
    /// `assistant/message`.
    pub const ASSISTANT_MESSAGE: &str = "assistant/message";
    /// `assistant/attempt`.
    pub const ASSISTANT_ATTEMPT: &str = "assistant/attempt";
    /// `tool/call`.
    pub const TOOL_CALL: &str = "tool/call";
    /// `tool/result`.
    pub const TOOL_RESULT: &str = "tool/result";
    /// `operation/intent`.
    pub const OPERATION_INTENT: &str = "operation/intent";
    /// `operation/dispatched`.
    pub const OPERATION_DISPATCHED: &str = "operation/dispatched";
    /// `operation/settled`.
    pub const OPERATION_SETTLED: &str = "operation/settled";
    /// `operation/unknown`.
    pub const OPERATION_UNKNOWN: &str = "operation/unknown";
    /// `approval/requested`.
    pub const APPROVAL_REQUESTED: &str = "approval/requested";
    /// `approval/decided`.
    pub const APPROVAL_DECIDED: &str = "approval/decided";
    /// `subagent/activated`.
    pub const SUBAGENT_ACTIVATED: &str = "subagent/activated";
    /// `subagent/settled`.
    pub const SUBAGENT_SETTLED: &str = "subagent/settled";
    /// `workflow/started`.
    pub const WORKFLOW_STARTED: &str = "workflow/started";
    /// `workflow/node-settled`.
    pub const WORKFLOW_NODE_SETTLED: &str = "workflow/node-settled";
    /// `workflow/settled`.
    pub const WORKFLOW_SETTLED: &str = "workflow/settled";
    /// `compaction`.
    pub const COMPACTION: &str = "compaction";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolCallId;
    use uuid::Uuid;

    #[test]
    fn event_round_trips_through_wire() {
        let event = SessionEvent {
            seq: SessionSeq(7),
            time: Timestamp(1_700_000_000_000),
            data: SessionEventData::ToolCall {
                turn: TurnId(1),
                step: StepId(2),
                call: ToolCallId("call_1".to_owned()),
                name: "tool-shell".to_owned(),
                arguments: "{\"cmd\":\"ls\"}".to_owned(),
            },
        };
        let text = serde_json::to_string(&event).expect("serializes");
        let back: SessionEvent = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, event, "wire text was {text}");
    }

    #[test]
    fn unknown_event_round_trips_with_tag() {
        let event = SessionEvent {
            seq: SessionSeq(0),
            time: Timestamp(0),
            data: SessionEventData::Unknown {
                tag: "plugin/telemetry".to_owned(),
                payload: serde_json::json!({ "v": 1 }),
                ignorable: true,
                surface: None,
            },
        };
        let text = serde_json::to_string(&event).expect("serializes");
        let back: SessionEvent = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, event, "wire text was {text}");
    }

    #[test]
    fn header_round_trips() {
        let header = SessionHeader {
            version: SESSION_FORMAT_VERSION,
            id: SessionId(Uuid::new_v4()),
            created_at: Timestamp(1),
            parent_session: None,
        };
        let text = serde_json::to_string(&header).expect("serializes");
        let back: SessionHeader = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, header, "wire text was {text}");
    }
}

/// One live token fragment of an assistant answer in flight. Unlike
/// ledger events this is TRANSIENT: never assigned a seq, never
/// persisted, never replayed — consumers treat it as lossy, with the
/// committed `assistant/message` as the authoritative settle.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AssistantDelta {
    /// The turn the fragment belongs to.
    pub turn: crate::session::TurnId,
    /// The step (model attempt) the fragment belongs to.
    pub step: crate::session::StepId,
    /// The text fragment as it arrived from the model.
    pub fragment: String,
}

/// The wire layer's own error: the two failure shapes encoding and
/// decoding session lines can hit. It lives HERE (contract) because the
/// wire codec does — a plugin's richer error can wrap this one.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WireError {
    /// A payload could not serialize (an invariant bug, not user input).
    #[error("session payload not serializable: {detail}")]
    NotSerializable {
        /// The serializer's complaint.
        detail: String,
    },
    /// A line was not valid JSON or not a well-formed event envelope.
    #[error("bad session wire line: {detail}")]
    BadWire {
        /// What made it malformed.
        detail: String,
    },
    /// A tag this build does not know carried `ignorable: false`.
    #[error("unknown session event tag: {0}")]
    UnknownMandatoryVariant(String),
}

/// Driver of an agent loop. Separate from [`SessionId`] even when one agent
/// owns exactly one session (contract §1).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct AgentId(
    /// Unique agent identity.
    pub Uuid,
);

/// Identity of one canonical, append-only session log.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SessionId(
    /// Unique session identity.
    pub Uuid,
);

/// Monotone committed event cursor within one session. Immutable and ordered;
/// accepted append batches have no gaps (contract §4). Contiguity is the
/// assignment rule: an accepted event's seq equals the log length before it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct SessionSeq(
    /// Committed event ordinal; `u64` cannot be negative, so no sentinel
    /// (upstream uses `-1`; Prax uses `Option<SessionSeq>` instead).
    pub u64,
);

/// Identity of one `ReAct` turn inside a session. Replay-stable: once committed,
/// a turn keeps its identity across restarts.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct TurnId(
    /// Turn number, monotone within a session.
    pub u64,
);

/// Identity of one `ReAct` step inside a turn. Replay-stable.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct StepId(
    /// Step number, monotone within a turn.
    pub u64,
);

/// Identity of one model attempt inside a step (contract §4: a settled
/// non-user-visible attempt is committed as `assistant/attempt`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct AttemptId(
    /// Attempt number, monotone within a step.
    pub u64,
);

/// Identity of one compaction marker (contract §4: the log is never
/// rewritten; a compaction is an event).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CompactionId(
    /// Unique compaction identity.
    pub Uuid,
);

/// Identity of one external-effect intent recorded in the operation ledger
/// (contract §4). Durable across restarts and never reused for a different
/// payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct OperationId(
    /// Unique operation identity.
    pub Uuid,
);

/// The summary seam: how the structured summary is produced. Production
/// calls the LLM; tests script it. Async, mirroring
/// [`crate::llm::ModelClient`]: compaction awaits the summary on its
/// caller's executor, so an implementation never has to bridge a sync
/// trait with `block_in_place` (which exists only on multi-thread
/// runtimes) or runtime sniffing.
pub trait Summarizer: Send + Sync {
    /// Produce a structured summary of the compacted prefix.
    fn summarize<'a>(
        &'a self,
        events: &'a [crate::session::SessionEvent],
    ) -> Pin<Box<dyn Future<Output = String> + Send + 'a>>;
}
