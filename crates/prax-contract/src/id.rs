//! Identity types of the `server` profile (contract §1).
//!
//! Every identity is a newtype: construction sites are traceable, distinct
//! identities cannot be mixed, and — unlike the upstream TS branding, which is
//! a compile-time-only cast — the Rust types are real at every boundary.
//! Where upstream uses bare counters, Prax keeps distinct replay-stable
//! types; where upstream identifies an agent with its session, Prax keeps
//! the two separate.
//!
//! Identities are opaque: the contract never parses their contents, and no
//! identity may be cast into another (including Cordis `FiberId`, which
//! belongs to plugin lifecycle and never equals an application identity).

use uuid::Uuid;

// ---------------------------------------------------------------------------
// GROUP 1 — CALLER & ADMISSION
//
// Function: the outer edge of the system (the gateway): who is asking
// (`PrincipalId`), which resources the command may touch (`WorkspaceId`),
// and whether this exact ask has arrived before (`CommandId`, the
// idempotency key).
//
// Situation: a user hits "send" in the frontend. The request crosses a
// flaky network, times out client-side, and the frontend retries — two
// identical "do this" messages arrive at the gateway.
//
// Mechanism:
// 1. The gateway authenticates the connection and mints `PrincipalId`
//    (who is asking). Every command re-checks it; access is never
//    inferred from which plugin realm forwarded the message.
// 2. The command carries its `WorkspaceId` — the only set of resources it
//    may touch. Being able to *see* a workspace is not permission to act
//    in it.
// 3. Admission mints a `CommandId`, unique per principal + target +
//    action. First arrival: recorded, executed. The retry carries the
//    same CommandId, is recognized as a duplicate, and starts nothing.
// ---------------------------------------------------------------------------

/// Authorized caller of a command. Access is checked on every command and
/// effect, never inferred from a Cordis `ServiceRealm`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PrincipalId(
    /// Opaque principal name issued by the gateway's authentication layer.
    pub String,
);

/// Workspace whose resources a command may touch. Scope visibility is not
/// authorization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceId(
    /// Opaque workspace name.
    pub String,
);

/// Idempotency key of one external command. Unique per authenticated
/// principal + target + action, with a bounded retention policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CommandId(
    /// Opaque command key minted by the admission layer.
    pub String,
);

// ---------------------------------------------------------------------------
// GROUP 2 — SESSION & CONVERSATION TIMELINE
//
// Function: the hierarchy of the durable conversation: agent → session
// log → gap-free event cursor; inside each turn → step → model attempt;
// compaction included as just another event.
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
//    call within a step — a retry inside a step gets its own AttemptId,
//    and a settled non-user-visible attempt is committed as
//    `assistant/attempt`.
// 4. When the log grows too large, `CompactionId` marks a compaction
//    event: the log is never rewritten — the summary is appended.
//
// All identities here are replay-stable: after the restart, every id
// names exactly what it named before, so the whole conversation replays.
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// GROUP 3 — MODEL & TOOLS
//
// Function: one model/tool interaction: a fully-assembled tool call
// (`ToolCallId`), the provider-side request for correlation
// (`ProviderRequestId`), and the frozen tool-registration generation of a
// step (`Generation`).
//
// Situation: mid-step, the model streams back a tool call ("run
// `cargo test`"); the provider stream hiccups; meanwhile an operator
// reloads a tool plugin.
//
// Mechanism:
// 1. Tool-call arguments arrive as fragments. The streaming assembler
//    collects them; a call is executable only once complete. The
//    provider's call id becomes `ToolCallId` — or, when the provider
//    omits one, the assembler mints it.
// 2. Each network attempt carries a `ProviderRequestId` so that a
//    provider-side failure or log line can be matched back to the exact
//    request that caused it.
// 3. The tool registry bumps its `Generation` counter on every
//    (re)registration. A step freezes the snapshot and generation it
//    saw; a handle from an older generation fails with StaleGeneration
//    instead of silently using changed tools. The reload above therefore
//    affects only steps that start after it.
// ---------------------------------------------------------------------------

/// Identity of one model-issued tool call. Provider-issued, or synthesized by
/// the streaming assembler when the provider omits one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ToolCallId(
    /// Opaque provider call id.
    pub String,
);

/// Identity of one provider-side request, for correlation in failures and
/// logs (contract §3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ProviderRequestId(
    /// Opaque provider request id.
    pub String,
);

/// Frozen registration generation (contract §5). A tool snapshot and model
/// configuration are frozen per step; later plugin reloads affect only
/// subsequent steps, and stale handles fail with
/// [`StaleGeneration`](crate::error::Error::StaleGeneration).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Generation(
    /// Monotone generation counter owned by the registry.
    pub u64,
);

// ---------------------------------------------------------------------------
// GROUP 4 — EXTERNAL EFFECTS & APPROVALS
//
// Function: the ledger of what leaves the process: every external-effect
// intent gets a unique `OperationId`; a human decision is bound exactly
// once by `ApprovalId`.
//
// Situation: the agent decides to run a shell command — an effect on the
// world outside the process. Policy says "ask a human first". The process
// crashes right after the OS accepted the command but before any output
// came back.
//
// Mechanism:
// 1. Before dispatch, the intent enters the operation ledger with a fresh
//    `OperationId` — minted once, durable across restarts, never reused
//    for a different payload. That durability is what makes the ledger
//    worth consulting after a crash.
// 2. If policy demands a human, an `ApprovalId` binds the exact decision
//    request — operation hash + principal + scope + expiry — and is
//    decided at most once; the expiry in the binding is what lets a
//    stale pending decision settle.
// 3. After restart, recovery walks the ledger: an OperationId whose
//    receipt never arrived is reported as `EffectStatus::UnknownEffect`
//    (see the error module) — "it may have happened" is recorded as a
//    fact, never guessed away as success or failure.
// ---------------------------------------------------------------------------

/// Identity of one external-effect intent recorded in the operation ledger
/// (contract §4). Durable across restarts and never reused for a different
/// payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct OperationId(
    /// Unique operation identity.
    pub Uuid,
);

/// Identity of one policy decision request. Bound to an operation hash,
/// principal, scope, and expiry; decided at most once (contract §6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ApprovalId(
    /// Unique approval identity.
    pub Uuid,
);

// ---------------------------------------------------------------------------
// GROUP 5 — ORCHESTRATION
//
// Function: the agent's children: one subagent activation
// (`ActivationId`), one workflow run (`WorkflowRunId`), and one node
// occurrence within a run (`WorkflowNodeId`).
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
// 2. Each workflow run gets a `WorkflowRunId`; each occurrence of a node
//    within it gets a `WorkflowNodeId` — so the same logical node,
//    executed twice by a retry, remains two distinct settlements.
// 3. All three are random Uuids rather than counters: children run in
//    parallel, so there is no global sequence to count with.
// ---------------------------------------------------------------------------

/// Identity of one subagent activation, stable across restart; ancestry is
/// recorded by the session events (contract §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ActivationId(
    /// Unique activation identity.
    pub Uuid,
);

/// Identity of one workflow run, stable across restart (contract §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkflowRunId(
    /// Unique run identity.
    pub Uuid,
);

/// Identity of one node settlement inside a workflow run (contract §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorkflowNodeId(
    /// Unique node-occurrence identity.
    pub Uuid,
);
