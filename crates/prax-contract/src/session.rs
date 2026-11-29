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
//! The session plugin owns append validation and commit; this module is
//! the data, the vocabulary, and the store seam consumers call through.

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
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::approval::ApprovalId;
use crate::auth::PrincipalId;
use crate::orchestration::{ActivationId, WorkflowNodeId, WorkflowRunId};
use uuid::Uuid;

// Re-exported so an implementor of [`SessionLog`] names the receiver
// type of the subscribe pair at the contract's tokio version, without a
// direct tokio dependency.
pub use tokio::sync::broadcast;

/// Milliseconds since the Unix epoch, as committed with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp(
    /// Epoch milliseconds.
    pub u64,
);

/// Cap on the inline prior content of a [`FileSnapshot`] (256 KiB). Larger
/// prior files are NOT stored — `truncated` says so — because a faithful
/// restore must never write back a partial prefix as if it were the whole
/// file.
pub const FILE_SNAPSHOT_CAP_BYTES: usize = 256 * 1024;

/// The state of a file BEFORE one write/edit operation, recorded on the
/// operation's intent so a rewind can restore it.
///
/// Encoding, honest by construction:
/// - `inline: None` — the file did NOT exist before the operation; a
///   rewind removes it (never writes an empty file over the absence);
/// - `inline: Some(text)` — the file existed with exactly `text` (possibly
///   empty) as its content;
/// - `truncated: true` — the prior content exceeded
///   [`FILE_SNAPSHOT_CAP_BYTES`] and is NOT stored; a faithful restore is
///   impossible, so a rewind of that operation refuses instead of writing
///   back a partial prefix.
///
/// The heuristic boundary, stated: a snapshot covers the file tools'
/// own writes and edits only — shell commands and external processes
/// mutate files no intent ever snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    /// The workspace-relative path of the file, exactly as the tool call
    /// named it.
    pub path: String,
    /// The content BEFORE the operation, when it existed and fit the cap.
    #[serde(default)]
    pub inline: Option<String>,
    /// Whether the prior content exceeded [`FILE_SNAPSHOT_CAP_BYTES`] and
    /// was therefore not stored.
    #[serde(default)]
    pub truncated: bool,
}

/// One item of the agent's task list ([`SessionEventData::Todo`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    /// What the task is, in the model's own words.
    pub content: String,
    /// Where the task stands.
    pub status: TodoStatus,
}

/// The status of one [`TodoItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "a CLOSED status set: the todo tool's schema pins exactly \
              these three, and its parser already refuses anything else"
)]
pub enum TodoStatus {
    /// Not started.
    Pending,
    /// Under way (at most one at a time, by convention of the writer).
    InProgress,
    /// Done.
    Completed,
}

/// The whole task list, replaced wholesale by each `todo` event: every
/// event of this kind carries the FULL list, never a delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoList {
    /// The tasks, in the order the model maintains them.
    pub items: Vec<TodoItem>,
}

impl From<TodoList> for SessionEventData {
    fn from(list: TodoList) -> Self {
        Self::Todo(list)
    }
}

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
/// (contract §4). Replays derive the model-visible surface from the log;
/// every current producer appends. (A `Replace` op that rewrote a
/// committed span existed on paper only — zero producers, zero readers —
/// and was removed; reintroduce it together with its replay semantics,
/// not as vocabulary alone.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SurfaceOp {
    /// Append this message to the model-visible surface.
    Append,
}

/// Surface intent of an `assistant/message` event. Assistant messages are
/// never derived from other events, so this type carries no source
/// references — the invariant is structural.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantSurface {
    /// What happens to the model-visible surface.
    pub op: SurfaceOp,
}

/// Surface intent of user/system/tool-result messages. Old log lines
/// that still carry the removed `source_event_seqs` citation key
/// deserialize unchanged (unknown surface keys are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedSurface {
    /// What happens to the model-visible surface.
    pub op: SurfaceOp,
}

/// Why a turn ended (upstream `TurnEndReasonMap`; `forked` is kept because
/// context fork is an explicit mode, contract §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TurnEndReason {
    /// The driver finished the turn normally.
    Completed,
    /// The model/provider failed terminally for this turn.
    Error {
        /// Provider failure details.
        failure: crate::llm::LlmFailure,
    },
    /// The model hit the token budget (or the per-turn step budget —
    /// the durable log names this reason for both; see
    /// docs/RED-TEAM-REPORT.md).
    MaxTokens,
    /// The turn was interrupted (operator cancel or reconnect
    /// semantics). This is the produced cancellation vocabulary:
    /// requested cancellations settle here, not in a separate abort
    /// reason.
    Interrupted,
    /// The session was forked from this point. Roadmap vocabulary
    /// (context fork, contract §7): no producer exists yet; a forked
    /// session log written by a future build must still replay here.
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
        /// The file's state BEFORE the operation, when the effect is a
        /// write/edit that captured one; `None` for every other effect
        /// (and for intents recorded before the field existed — the
        /// default keeps old ledgers loading unchanged).
        #[serde(default)]
        before: Option<FileSnapshot>,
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
    /// The request was withdrawn before a decision. Upstream-parity
    /// vocabulary (the closed set is `allowed-once | rejected |
    /// cancelled | unavailable`); no producer exists yet — a withdrawal
    /// path (gateway "cancel request") is the anticipated consumer, and
    /// logs from such a build must still replay here.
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
    /// The agent's whole task list, replaced by this event (the `todo`
    /// tool's durable state; the newest event of this kind is the list).
    Todo(TodoList),
    /// A file operation recorded in the ledger was undone (rewound): the
    /// file's content was restored to the state its intent snapshot
    /// captured. Rewinding the same operation twice is refused by the
    /// rewind tool on this marker.
    Rewound {
        /// The undone operation.
        operation: OperationId,
    },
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
    /// `todo/state` — the agent's whole task list (additive: readers older
    /// than the field replay it as an ignorable unknown event).
    pub const TODO_STATE: &str = "todo/state";
    /// `file/rewound` — a ledgered file operation was undone (additive).
    pub const FILE_REWOUND: &str = "file/rewound";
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
    /// Produce a structured summary of the compacted prefix. A failure
    /// (`SummaryFailed`) refuses the compaction: the caller commits
    /// nothing, so the turns a placeholder would have retired stay in
    /// the model's view.
    fn summarize<'a>(
        &'a self,
        events: &'a [crate::session::SessionEvent],
    ) -> Pin<Box<dyn Future<Output = Result<String, CompactionError>> + Send + 'a>>;
}

// ---------------------------------------------------------------------------
// The session-store seam
//
// The store and the live log as every consumer calls them. The session
// plugin implements both over its event-sink-backed core and publishes
// the implementation under `prax/session-store` through
// the `SessionStore` trait; the approval and checkpoint engines,
// the gateway, and the orchestration tools resolve that slot and see
// only the traits — a second store drops in without touching a consumer,
// and no consumer depends on the session plugin.
// ---------------------------------------------------------------------------

/// Failure of a session operation.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The batch payload cannot be represented on the wire, so it may not
    /// enter the log.
    #[error("event is not wire-serializable: {detail}")]
    NotSerializable {
        /// Why serialization failed.
        detail: String,
    },
    /// A log line does not match the wire format.
    #[error("bad wire data: {detail}")]
    BadWire {
        /// What was wrong with the line.
        detail: String,
    },
    /// An append was attempted from inside the publish path of the same
    /// session on the same thread.
    #[error("session append cannot reenter while another append is being published")]
    ReentrantAppend,
    /// The persistence backend refused or failed.
    #[error("persistence failed: {detail}")]
    Persistence {
        /// Backend diagnostic.
        detail: String,
    },
    /// No session exists under this id.
    #[error("unknown session")]
    UnknownSession,
}

/// The contract-layer wire error folds into the session error: callers
/// of the store see one error type, while the codec stays plugin-free.
impl From<WireError> for SessionError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::NotSerializable { detail } => Self::NotSerializable { detail },
            WireError::BadWire { detail } => Self::BadWire { detail },
            WireError::UnknownMandatoryVariant(tag) => Self::BadWire {
                detail: format!("unknown mandatory tag {tag}"),
            },
        }
    }
}

/// What the model sees of one session: the model-visible messages in
/// commit order. The durable log is truth; this is a view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Projection {
    /// Model-visible messages in commit order.
    pub messages: Vec<crate::llm::RequestMessage>,
}

/// Wall-clock now, in epoch milliseconds.
#[must_use]
pub fn now_millis() -> Timestamp {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0_u64, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    Timestamp(millis)
}

/// The live log of one open session, as consumers call it: append,
/// replay, project, and subscribe. Implemented by the session plugin over
/// its in-memory log plus persistence sink; every method a consumer
/// calls today and nothing else.
pub trait SessionLog: Send + Sync {
    /// The session identity.
    fn id(&self) -> SessionId;

    /// Commit a batch of events atomically: assign contiguous seqs,
    /// persist, then publish. A failure leaves the log as it was.
    ///
    /// # Errors
    ///
    /// [`SessionError::NotSerializable`] refuses the whole batch before
    /// any commit; [`SessionError::Persistence`] rolls back the in-memory
    /// log; [`SessionError::ReentrantAppend`] refuses same-thread reentry
    /// from an observer.
    fn append(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError>;

    /// Committed events with `seq >= from` (all events when `None`).
    fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent>;

    /// The model-visible projection of the committed log; compaction
    /// markers replace the summarized prefix with the summary here.
    fn projection(&self) -> Projection;

    /// Subscribe to live commits from now on. The channel holds a bounded
    /// backlog: a subscriber that falls further behind receives
    /// [`RecvError::Lagged`](tokio::sync::broadcast::error::RecvError::Lagged)
    /// — treat the live feed as best-effort and re-read
    /// [`events`](Self::events) (the durable truth) after any gap.
    fn subscribe(&self) -> broadcast::Receiver<SessionEvent>;

    /// Subscribe to the transient token-delta feed (lossy, live only —
    /// a late subscriber sees nothing until the next fragment).
    fn subscribe_transient(&self) -> broadcast::Receiver<AssistantDelta>;

    /// Publish one transient delta: never ledgered, never replayed.
    fn publish_transient(&self, delta: AssistantDelta);

    /// Whether the log already holds a `Settled` record for `operation`;
    /// the checkpoint policy refuses a second settlement on this.
    fn is_settled(&self, operation: &OperationId) -> bool;
}

/// The session store: the one place sessions are created and opened.
/// Implemented by the session plugin; consumers resolve it through
/// the trait object and never name the concrete store.
pub trait SessionStore: Send + Sync {
    /// Create a fresh session (optionally under a parent, for subagent
    /// lineage) and commit its header; the store mints the id.
    ///
    /// # Errors
    ///
    /// The first persistence failure; nothing is registered then.
    fn create(
        &self,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<SessionHandle, SessionError>;

    /// Create the session with the caller's `id` (optionally under a
    /// parent) and commit its header — the path for an identity minted
    /// upstream. A duplicate id is refused before anything durable
    /// happens.
    ///
    /// # Errors
    ///
    /// [`SessionError::Persistence`] when a session with this id already
    /// exists — live or durable in the sink; otherwise the first
    /// persistence failure, with nothing registered then.
    fn create_with_id(
        &self,
        id: SessionId,
        parent: Option<SessionId>,
        now: Timestamp,
    ) -> Result<SessionHandle, SessionError>;

    /// Open a session by id: a live one, or restored from persistence.
    ///
    /// # Errors
    ///
    /// [`SessionError::UnknownSession`] when nothing is stored under the
    /// id; [`SessionError::Persistence`] when the stored log cannot be
    /// replayed.
    fn open(&self, id: &SessionId) -> Result<SessionHandle, SessionError>;

    /// Every durable session, most recently written first: `(id, last
    /// durable write)` pairs. The ordering fact is the backend's own
    /// last-write time, so a frontend picks the newest session without
    /// ever touching the store's directory. The default lists nothing:
    /// backends without a durable listing (memory-only) keep the
    /// honest empty answer.
    fn list_recent(&self) -> Vec<(SessionId, Timestamp)> {
        Vec::new()
    }
}

/// A live session handle: the consumer's view of one session log.
/// Cloning gives another handle to the same log; the methods are the
/// consumer-facing surface of [`SessionLog`], so a consumer never needs
/// the trait in scope.
#[derive(Clone)]
pub struct SessionHandle {
    log: Arc<dyn SessionLog>,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("id", &self.log.id())
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// A handle over one live log.
    #[must_use]
    pub fn new(log: Arc<dyn SessionLog>) -> Self {
        Self { log }
    }

    /// The session identity.
    #[must_use]
    pub fn id(&self) -> SessionId {
        self.log.id()
    }

    /// Commit a batch atomically (see [`SessionLog::append`]).
    ///
    /// # Errors
    ///
    /// Whatever the log refuses: an unserializable payload, a persistence
    /// failure, or a reentrant append.
    pub fn append(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.log.append(batch, now)
    }

    /// Committed events with `seq >= from` (all events when `None`).
    #[must_use]
    pub fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent> {
        self.log.events(from)
    }

    /// The model-visible projection of the committed log.
    #[must_use]
    pub fn projection(&self) -> Projection {
        self.log.projection()
    }

    /// Subscribe to live commits (see [`SessionLog::subscribe`]).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.log.subscribe()
    }

    /// Subscribe to the transient token-delta feed.
    #[must_use]
    pub fn subscribe_transient(&self) -> broadcast::Receiver<AssistantDelta> {
        self.log.subscribe_transient()
    }

    /// Publish one transient delta: never ledgered, never replayed.
    pub fn publish_transient(&self, delta: AssistantDelta) {
        self.log.publish_transient(delta);
    }

    /// Whether the log already holds a `Settled` record for `operation`.
    pub fn is_settled(&self, operation: &OperationId) -> bool {
        self.log.is_settled(operation)
    }
}

// ---------------------------------------------------------------------------
// The agent-registry seam
//
// Agents and idempotent admission as every frontend calls them: mint an
// agent with its session, look it up, open its log, and admit a command
// at most once. The registry plugin implements the trait over its
// concrete registry and publishes it under `prax/agent-registry` through
// the `AgentRegistry` trait; the gateway receives it and names no
// registry crate — a second registry drops in without touching it. The
// admission vocabulary it builds on (`PrincipalId`, `CommandId`) lives
// in [`crate::auth`].
// ---------------------------------------------------------------------------

/// Failure of a registry operation.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// No agent exists under this id.
    #[error("unknown agent")]
    UnknownAgent,
    /// The session store refused a session operation.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
}

/// One live agent: its identity, its owner, and its session.
#[derive(Debug, Clone)]
pub struct AgentEntry {
    /// The agent identity.
    pub id: AgentId,
    /// Who owns this agent.
    pub principal: PrincipalId,
    /// The agent's canonical session.
    pub session: SessionId,
}

/// An admitted command, deduplicated by `(principal, agent, command_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedCommand {
    /// Who submitted it.
    pub principal: PrincipalId,
    /// Which agent it targets.
    pub agent: AgentId,
    /// The caller's idempotency key.
    pub command: crate::auth::CommandId,
}

/// What a submission returned.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admission {
    /// First time this command id was seen: it is queued.
    Admitted,
    /// Seen before (a reconnect replay, a client retry): nothing queued,
    /// nothing failed — the original admission still stands.
    Duplicate,
}

/// The agent-registry seam: frontends create agents, look them up, and
/// admit commands exactly once through this interface. Implemented by the
/// composition root; consumers receive the [`AgentRegistry`] trait
/// and never name the concrete registry. (Session handles are opened
/// through the session store's own seam — `SessionStore::open` — not
/// here.)
pub trait AgentRegistry: Send + Sync {
    /// Create an agent with its own fresh session.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Session`] when the session store refuses.
    fn create(&self, principal: PrincipalId, now: Timestamp) -> Result<AgentEntry, RegistryError>;

    /// Look one agent up.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] when the id is not registered.
    fn get(&self, agent: &AgentId) -> Result<AgentEntry, RegistryError>;

    /// The agent that owns `session` — the reverse of [`AgentEntry`]'s
    /// `session` field, for callers that hold a session id and need the
    /// real owning agent (effect audit trails). The default refuses:
    /// registries without a reverse index name no agent.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] when no registered agent owns
    /// the session.
    fn agent_for(&self, _session: &SessionId) -> Result<AgentId, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    /// Bind a NEW agent to an EXISTING durable session — the reopen
    /// path's need: turns are admitted per agent, and a frontend that
    /// reopened a session must be able to continue it, so the bound
    /// entry's canonical session is `session` itself. The default
    /// refuses: a registry that cannot bind names no agent (the way
    /// [`AgentRegistry::agent_for`]'s default does).
    ///
    /// # Errors
    ///
    /// [`RegistryError::Session`] when `session` is unknown to the
    /// store or the store refuses.
    fn create_for(
        &self,
        _principal: PrincipalId,
        _now: Timestamp,
        _session: &SessionId,
    ) -> Result<AgentEntry, RegistryError> {
        Err(RegistryError::UnknownAgent)
    }

    /// Admit a command, at most once per
    /// `(principal, agent, command_id)`. A replay returns
    /// [`Admission::Duplicate`] and queues nothing — a reconnecting
    /// client never double-runs its command.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownAgent`] for an unknown agent.
    fn submit(&self, command: AdmittedCommand) -> Result<Admission, RegistryError>;
}

// ---------------------------------------------------------------------------
// The compactor seam
//
// Post-turn context maintenance as the agent loop's turn boundary calls
// it: decide whether a session crossed the threshold, and compact it
// now. The compaction engine implements the trait over its engine
// (summaries come from the [`Summarizer`] seam above); the composition
// root constructs it and hands it to the loop — which names no
// compaction crate, so an alternative strategy drops in without a loop
// edit.
// ---------------------------------------------------------------------------

/// Compaction failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum CompactionError {
    /// The session store refused.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
    /// Compaction landed at an unsafe boundary (a tool call is awaiting
    /// settlement — never compact mid-step).
    #[error("cannot compact: a tool call is awaiting settlement")]
    UnsafeBoundary,
    /// Nothing to compact (fewer events than the minimum).
    #[error("nothing to compact: the log is too short")]
    TooShort,
    /// The summary could not be produced — the model was unreachable or
    /// answered nothing. Nothing is committed: retiring real turns under
    /// a placeholder would lose context silently.
    #[error("compaction summary failed: {detail}")]
    SummaryFailed {
        /// Why: the provider's refusal or the empty answer, verbatim.
        detail: String,
    },
}

/// The compactor seam: post-turn maintenance (the agent loop's turn
/// boundary) and a frontend's manual compaction check and compact a
/// session through this interface. The compaction engine implements it
/// over its engine; the composition root constructs it and hands it to
/// every consumer, which names no compaction crate.
pub trait Compactor: Send + Sync {
    /// Whether the session has crossed the compaction threshold.
    fn should_compact(&self, session: &SessionHandle) -> bool;

    /// Compact now: verify the boundary is safe, produce the summary,
    /// commit the marker. The log is **never** rewritten — the marker is
    /// an event. Awaited on the caller's executor (the [`Summarizer`]
    /// seam is async, mirroring the model client).
    ///
    /// # Errors
    ///
    /// [`CompactionError::UnsafeBoundary`] mid-step;
    /// [`CompactionError::TooShort`] for a short log; the session
    /// store's refusal.
    fn compact<'a>(
        &'a self,
        session: &'a SessionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<CompactionId, CompactionError>> + Send + 'a>>;
}
