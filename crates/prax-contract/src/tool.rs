//! Tool registry and executor boundary (contract §5).
//!
//! The registry owns schema registration leases and the frozen per-step
//! [`ToolSnapshot`]; the executor receives one [`ToolBatch`], validates each
//! call, schedules bounded parallel-safe calls and exclusive effectful calls,
//! preserves model call order in results, and settles each accepted
//! operation through the single session writer.
//!
//! Cancellation is a Rust token (upstream fuses and replaces shared
//! `AbortSignal`s; the ported contract is that caller cancellation can never
//! be detached — the mechanism is not copied).

// ---------------------------------------------------------------------------
// GROUP — TOOLS
//
// Function: the tool registry and executor boundary: a frozen per-step
// snapshot (`ToolSnapshot` + `Generation`), one validated `ToolBatch`,
// scheduling rules, and how each call settles (`ToolOutcome`).
//
// Situation: mid-step, the model streams back a tool call ("run
// `cargo test`"); the provider stream hiccups; meanwhile an operator
// reloads a tool plugin.
//
// Mechanism:
// 1. Tool-call arguments arrive as fragments (see the llm module); a call
//    (`ToolCallId` — provider-issued, or minted by the streaming
//    assembler when the provider omits one) is executable only once
//    complete.
// 2. The registry bumps its `Generation` counter on every
//    (re)registration. A step freezes the snapshot and generation it
//    saw; a handle from an older generation fails with StaleGeneration
//    instead of silently using changed tools. The reload above therefore
//    affects only steps that start after it.
// 3. The executor receives one batch, validates each call, schedules
//    bounded parallel-safe calls and exclusive effectful calls, preserves
//    model call order in results, and settles each accepted call.
// ---------------------------------------------------------------------------

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Error, PolicyRef, Receipt};
use crate::llm::{ContentBlocks, ToolSchema};
use crate::session::{AgentId, OperationId, SessionId, StepId, TurnId};

/// Re-exported so callers can name the matching version (the batch carries
/// the token by design; dropping it would invent a second cancellation
/// mechanism).
pub use tokio_util::sync::CancellationToken;

/// A namespaced, collision-free tool name (§5).
/// # Examples
///
/// ```
/// use prax_contract::tool::NamespacedName;
///
/// let bash = NamespacedName {
///     namespace: "tool-shell".to_owned(),
///     name: "bash".to_owned(),
/// };
/// assert_eq!(bash.to_string(), "tool-shell/bash");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamespacedName {
    /// Namespace (plugin id, MCP server name, …).
    pub namespace: String,
    /// Tool name within the namespace.
    pub name: String,
}

impl std::fmt::Display for NamespacedName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// The immutable tool set and configuration frozen for one model step (§5:
/// a step freezes the effective schema set before the model request; later
/// reloads affect only subsequent steps).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSnapshot {
    /// Registration generation of this snapshot.
    pub generation: Generation,
    /// Snapshot schema version, bumpable without a new generation.
    pub version: u32,
    /// The frozen admitted tool schemas.
    pub schemas: Vec<ToolSchema>,
}

/// The per-step tool-advertisement seam, living in the CONTRACT layer
/// so plugins never depend on plugins: the agent loop calls it, any
/// selector engine implements it (heuristic, needle, ...), and an
/// absent selector simply means "advertise the full set". An optimizer,
/// never a guard — implementers that error are rejected by the caller,
/// which then advertises the full set (the degrade contract).
pub trait StepSelector: Send + Sync {
    /// Pick the advertised subset for one step, given the step's
    /// driving query and the frozen registry snapshot.
    ///
    /// # Errors
    ///
    /// "I cannot select" — the caller falls back to the full set.
    fn advertise(&self, query: &str, snapshot: &ToolSnapshot) -> Result<Vec<ToolSchema>, String>;
}

/// How a call may be scheduled inside a batch (upstream scheduler: the first
/// call's mode gates the batch; `Exclusive` runs alone as a barrier).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Scheduling {
    /// Safe to run alongside other parallel calls in a bounded pool.
    Parallel,
    /// Must run alone; orders a barrier in the batch.
    Exclusive,
}

/// One validated model tool call entering execution. `arguments` are the
/// parsed, complete, schema-valid JSON (§3: a call is executable only then).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The model's call id.
    pub call_id: ToolCallId,
    /// Namespaced tool name.
    pub name: NamespacedName,
    /// Validated arguments.
    pub arguments: serde_json::Value,
}

/// Where a settled result came from, without lossy stringification (§5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    /// Which provider executed the call.
    pub provider: String,
    /// The ledger operation this execution settled, if it had external
    /// effects.
    pub operation: Option<OperationId>,
    /// The policy decision that admitted the execution.
    pub policy: Option<PolicyRef>,
}

/// How one tool call settled. `NotStarted` and `UnknownEffect` are the
/// first-class states upstream only reaches through repair codes.
/// # Examples
///
/// ```
/// use prax_contract::session::OperationId;
/// use prax_contract::tool::ToolOutcome;
///
/// let rejected = ToolOutcome::NotStarted; // refused before dispatch
/// let uncertain = ToolOutcome::UnknownEffect {
///     operation: OperationId(uuid::Uuid::new_v4()),
///     last_observed: None,
/// };
/// assert!(matches!(rejected, ToolOutcome::NotStarted));
/// assert!(matches!(uncertain, ToolOutcome::UnknownEffect { .. }));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ToolOutcome {
    /// Settled with a structured value and model-visible content.
    Succeeded {
        /// Canonical structured value.
        value: serde_json::Value,
        /// Model-visible presentation of the result.
        content: ContentBlocks,
        /// Execution provenance.
        provenance: Provenance,
    },
    /// Settled as failed; the error is safe to show to the model.
    Failed {
        /// The failure.
        error: Error,
        /// Model-visible failure content.
        content: ContentBlocks,
    },
    /// Rejected before dispatch; nothing happened (§5).
    NotStarted,
    /// Dispatch may have happened and no receipt exists. Automatic retry is
    /// forbidden unless a provider-specific contract proves safety (§5).
    UnknownEffect {
        /// The uncertain operation.
        operation: OperationId,
        /// The last observation, if any.
        last_observed: Option<Receipt>,
    },
}

/// One batch of validated calls handed to the executor for a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolBatch {
    /// The agent that owns the step.
    pub agent: AgentId,
    /// The session the results settle through.
    pub session: SessionId,
    /// Owning turn and step.
    pub step: (TurnId, StepId),
    /// The frozen tool snapshot this batch was validated against.
    pub snapshot: ToolSnapshot,
    /// The calls, in model order.
    pub calls: Vec<ToolCall>,
    /// Cancellation for the whole batch. Dropping or cancelling it must
    /// never detach from in-flight dispatches (ported upstream contract).
    #[serde(skip)]
    pub cancellation: CancellationToken,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaced_name_displays_with_separator() {
        let name = NamespacedName {
            namespace: "tool-shell".to_owned(),
            name: "bash".to_owned(),
        };
        assert_eq!(name.to_string(), "tool-shell/bash");
    }

    #[test]
    fn outcome_round_trips_through_wire() {
        let outcome = ToolOutcome::UnknownEffect {
            operation: OperationId(uuid::Uuid::new_v4()),
            last_observed: None,
        };
        let text = serde_json::to_string(&outcome).expect("serializes");
        let back: ToolOutcome = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, outcome, "wire text was {text}");
    }
}

/// The tool seam, in the CONTRACT layer so tool crates (aci, shell,
/// orchestration tools, ...) implement ONE interface and never depend on
/// the tools plugin (audit V-07/V-12).
/// Everything the registry needs to know about one tool: its model-facing
/// schema plus when it may run in parallel.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    /// Namespaced, collision-free name.
    pub name: NamespacedName,
    /// What the tool does, shown to the model.
    pub description: String,
    /// JSON schema of the arguments.
    pub parameters: serde_json::Value,
    /// Whether calls may run in parallel or are exclusive.
    pub scheduling: Scheduling,
}

impl ToolDefinition {
    /// A parallel-safe definition with the given schema.
    #[must_use]
    pub fn new(
        name: NamespacedName,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name,
            description: description.into(),
            parameters,
            scheduling: Scheduling::Parallel,
        }
    }

    /// Set the scheduling mode (effectful tools want [`Scheduling::Exclusive`]).
    #[must_use]
    pub fn with_scheduling(mut self, scheduling: Scheduling) -> Self {
        self.scheduling = scheduling;
        self
    }
}

/// A tool implementation. Synchronous on purpose: shells and I/O run on
/// the executor's blocking side; a tool that must not block implements
/// its own async internally.
pub trait ToolImpl: Send + Sync {
    /// The model-facing definition.
    fn definition(&self) -> ToolDefinition;

    /// Execute with validated arguments; return the settlement. Panics
    /// here abort the process — return `ToolOutcome::Failed` instead.
    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome;

    /// Session-aware execution: tools that own external effects (shells)
    /// override this to run their ledger transaction; plain tools keep
    /// the default and the executor falls back to [`invoke`](Self::invoke).
    fn invoke_with_session(
        &self,
        session: &crate::session::SessionId,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let _ = (session, arguments);
        None
    }

    /// Whether this tool runs its own guard chain for an `ask` policy
    /// verdict (permission → approval → revalidation). The executor
    /// passes an `ask` through ONLY to self-gated tools; anything else
    /// that the policy wants asked is refused closed — a tool without
    /// an approval path must never run on an open `ask`.
    fn self_gated(&self) -> bool {
        false
    }
}

/// The executor-level pre-dispatch verdict for one tool name — the
/// coarse policy boundary enforced for EVERY dispatched call, not just
/// the tools that carry their own guard chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    /// The policy allows this tool outright.
    Allow,
    /// The policy wants an approval before this tool runs; only
    /// [`ToolImpl::self_gated`] tools may proceed (they ask through
    /// their own chain).
    Ask,
    /// The policy refuses this tool, with the client-safe reason.
    Deny {
        /// Why the policy refuses, in client-safe wording.
        reason: String,
    },
}

/// Who answers the executor's pre-dispatch gate. Implemented by the
/// permission plugin's policy; published as
/// [`crate::service::PolicyGateBridge`](crate::service::PolicyGateBridge)
/// so the executor never depends on the policy plugin.
pub trait PolicyGate: Send + Sync {
    /// The pre-dispatch verdict for one tool name.
    fn gate(&self, tool: &NamespacedName) -> GateVerdict;
}

/// The publishable wrapper for a [`PolicyGate`] under the
/// `prax/policy-gate` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does).
pub struct PolicyGateService {
    /// The gate implementation.
    pub gate: Arc<dyn PolicyGate>,
}

impl std::fmt::Debug for PolicyGateService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolicyGateService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for PolicyGateService {
    const NAME: &'static str = <crate::service::PolicyGateBridge as cordis_core::Service>::NAME;
}

/// A retire token: dropping it does nothing (tokens are cheap data), but
/// handing it back to `ToolRegistryService::retire` removes exactly the
/// registration that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The registered tool's full name.
    pub name: String,
    /// The generation this registration belongs to.
    pub generation: Generation,
}

/// Identity of one model-issued tool call. Provider-issued, or synthesized by
/// the streaming assembler when the provider omits one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ToolCallId(
    /// Opaque provider call id.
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
