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
    /// Rejected before dispatch; nothing happened (§5). Durable outcome
    /// vocabulary: logs written by earlier builds record it, the session
    /// projection renders it, and the effect ledger's parallel
    /// [`crate::error::EffectStatus::NotStarted`] is produced today — but
    /// no current producer settles a tool call here.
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

/// Everything one session-aware tool call needs beyond its arguments.
/// The executor builds one PER CALL straight from the [`ToolBatch`] —
/// the context never invents a session, an agent, or a cancellation
/// token of its own.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// The session the call settles through.
    pub session: SessionId,
    /// The agent that owns the step — the REAL caller, for audit
    /// trails and ownership checks.
    pub agent: AgentId,
    /// The batch's cancellation token (shared, not a copy).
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

    /// Session-aware execution: tools that own external effects (shells,
    /// delegation) override this to run their ledger transaction against
    /// the call's [`ToolContext`]; plain tools keep the default and the
    /// executor falls back to [`invoke`](Self::invoke).
    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let _ = (ctx, arguments);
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
#[non_exhaustive]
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

/// What the policy says about one call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Decision {
    /// Dispatch without asking anyone.
    Allow,
    /// A human must approve this exact call first; the reason is shown to
    /// the approver.
    Ask {
        /// Why approval is required.
        reason: String,
    },
    /// Never dispatch this.
    Deny {
        /// Why the call is denied.
        reason: String,
    },
}

impl Decision {
    /// How restrictive the decision is (higher = tighter). Used for child
    /// ceilings: a child's effective decision is the *more* restrictive of
    /// the two.
    #[must_use]
    pub fn restrictiveness(&self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Ask { .. } => 1,
            Self::Deny { .. } => 2,
        }
    }
}

/// A decision plus the fingerprint of the policy that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedDecision {
    /// The decision itself.
    pub decision: Decision,
    /// Revision of the policy at decision time.
    pub policy_revision: u64,
    /// Rule count of the policy at decision time.
    pub rule_count: usize,
}

/// The verdict-policy seam: the policy BEHIND the gate, for tools that
/// carry their own guard chain (permission → `ask` ⇒ approval →
/// revalidation). [`PolicyGate`] answers the executor's coarse
/// pre-dispatch question; this seam adds what a self-gated tool needs —
/// decide, seal the decision for revalidation, and recheck the seal
/// right before dispatch so a policy swap between the two is caught.
pub trait VerdictPolicy: Send + Sync {
    /// The policy's decision for one tool call.
    fn decide(&self, tool: &NamespacedName) -> Decision;

    /// The argument-aware decision for one call: the tool-level
    /// [`Self::decide`], refined by a one-line summary of the call's
    /// arguments (`builtin/run` passes the command line). The default
    /// ignores the arguments, so implementors whose policy is
    /// tool-level only keep their verdicts and compile unchanged.
    fn decide_call(&self, tool: &NamespacedName, _args_summary: &str) -> Decision {
        self.decide(tool)
    }

    /// The simple commands of one command line, split the way THIS
    /// policy splits the line when it audits it (top-level `;`, `|`,
    /// `&`, newline; quotes and escapes honored). Presentation seam: a
    /// self-gated tool rates a compound ask at its WORST simple command
    /// instead of its first head. The default is empty — the caller then
    /// falls back to rating the whole line — so implementors without an
    /// argument-aware split compile unchanged. Never consulted for
    /// authorization; the verdicts above decide alone.
    fn simple_commands(&self, _line: &str) -> Vec<String> {
        Vec::new()
    }

    /// Seal a decision for later revalidation.
    fn seal(&self, decision: Decision) -> SealedDecision;

    /// Whether a decision made earlier against *this* policy is still
    /// valid — the policy is the same one that produced it.
    fn still_current(&self, sealed: &SealedDecision) -> bool;
}

/// The publishable wrapper for a [`VerdictPolicy`] under the
/// `prax/verdict-policy` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). The permission plugin publishes
/// it beside its concrete service; self-gated tools resolve it and see
/// only the trait.
pub struct VerdictPolicySlot {
    /// The verdict policy implementation.
    pub policy: Arc<dyn VerdictPolicy>,
}

impl std::fmt::Debug for VerdictPolicySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerdictPolicySlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for VerdictPolicySlot {
    const NAME: &'static str = <crate::service::VerdictPolicyBridge as cordis_core::Service>::NAME;
}

/// The child ceiling over the coarse gate vocabulary (contract §6): a
/// delegated agent's effective decision is the MORE RESTRICTIVE of the
/// parent's and the child's own — a child never gets more than its
/// parent. Contract-owned so the delegation tools never depend on the
/// policy plugin (same routing as [`PolicyGate`]); the permission
/// plugin implements it over its sealed policy and publishes it through
/// [`ChildCeilingSlot`].
pub trait ChildCeiling: Send + Sync {
    /// The effective ceiling verdict for admitting a child delegation
    /// at `tool`: the parent's and the child's own decisions
    /// intersected by the policy behind this seam. A `Deny` refuses the
    /// delegation itself.
    fn ceiling(&self, tool: &NamespacedName) -> GateVerdict;
}

/// The publishable wrapper for a [`ChildCeiling`] under the
/// `prax/child-ceiling` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). Named `Slot` like its sibling
/// seams: the composition root resolves this wrapper to wire the
/// orchestration ceiling, and the delegation tool sees only the trait —
/// the ceiling follows whatever engine published the slot, never one
/// plugin's concrete type.
pub struct ChildCeilingSlot {
    /// The child-ceiling implementation.
    pub ceiling: Arc<dyn ChildCeiling>,
}

impl std::fmt::Debug for ChildCeilingSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildCeilingSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ChildCeilingSlot {
    // The seam owns the `prax/child-ceiling` rendezvous name: it never
    // had a legacy duplicate, so the collapse left this slot as the one
    // place the name is written.
    const NAME: &'static str = "prax/child-ceiling";
}

/// A resolved tool: its definition plus the live implementation behind
/// the registry's current generation.
#[derive(Clone)]
pub struct ResolvedTool {
    /// The model-facing definition.
    pub definition: ToolDefinition,
    /// The implementation; call through the executor, not ad hoc.
    pub implementation: Arc<dyn ToolImpl>,
}

impl std::fmt::Debug for ResolvedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedTool")
            .field("definition", &self.definition)
            .finish_non_exhaustive()
    }
}

/// The registry seam, in the CONTRACT layer so tools register through an
/// interface: the executor, the built-in collection, the delegation
/// tools, and any other provider resolve THIS — never the concrete
/// registry type of one particular plugin (audit V-07 carried to its
/// end: a second registry implementation must drop in without touching
/// a consumer).
pub trait ToolRegistry: Send + Sync {
    /// Register a tool implementation. Refused when the name is taken
    /// (retire the old one first); success bumps the generation so older
    /// snapshots stop resolving.
    ///
    /// # Errors
    ///
    /// A conflict when the name already exists.
    fn register(&self, tool: Arc<dyn ToolImpl>) -> Result<Registration, Error>;

    /// Freeze the current admitted set into an immutable snapshot.
    fn snapshot(&self) -> ToolSnapshot;

    /// Resolve one tool through a snapshot: the name must exist **and**
    /// the snapshot generation must be current. Anything else fails
    /// closed rather than dispatching what the model never saw.
    ///
    /// # Errors
    ///
    /// [`Error::StaleGeneration`] when the snapshot is out of date or
    /// the name is unknown.
    fn resolve(&self, snapshot: &ToolSnapshot, name: &str) -> Result<ResolvedTool, Error>;
}

/// The publishable wrapper for a [`ToolRegistry`] under the
/// `prax/tool-registry` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). Named `Slot` because the
/// concrete plugin type already owns the `…Service` name; consumers
/// resolve this wrapper and see only the trait.
pub struct ToolRegistrySlot {
    /// The registry implementation.
    pub registry: Arc<dyn ToolRegistry>,
}

impl std::fmt::Debug for ToolRegistrySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistrySlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ToolRegistrySlot {
    const NAME: &'static str = <crate::service::ToolRegistry as cordis_core::Service>::NAME;
}

/// One settled call, in model order.
#[derive(Debug, Clone, PartialEq)]
pub struct SettledCall {
    /// The model's call id.
    pub call: ToolCallId,
    /// How it settled.
    pub outcome: ToolOutcome,
}

/// The executor seam, in the CONTRACT layer so the agent loop (and any
/// other driver) dispatches batches through an interface: the native
/// executor implements it today, a sandboxed or remote executor can
/// implement it tomorrow, and the driver never names either (audit
/// V-07's dispatch half).
pub trait ToolExecutor: Send + Sync {
    /// Execute one batch: resolve through the frozen snapshot, gate,
    /// schedule (bounded parallel / exclusive barrier), and settle in
    /// model order.
    fn execute(&self, batch: &ToolBatch, now: crate::session::Timestamp) -> Vec<SettledCall>;
}

/// The publishable wrapper for a [`ToolExecutor`] under the
/// `prax/tool-executor` slot (a trait object cannot carry the cordis
/// `Service::NAME`; this newtype does). Named `Slot` because the
/// concrete plugin type already owns the `…Service` name.
pub struct ToolExecutorSlot {
    /// The executor implementation.
    pub executor: Arc<dyn ToolExecutor>,
}

impl std::fmt::Debug for ToolExecutorSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolExecutorSlot").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ToolExecutorSlot {
    const NAME: &'static str = <crate::service::ToolExecutor as cordis_core::Service>::NAME;
}

/// A retire token: dropping it does nothing (tokens are cheap data), but
/// handing it back to the publishing registry's retire removes exactly the
/// registration that produced it. Retirement is a concrete-registry
/// operation, not contract vocabulary: the seam trait carries
/// register/snapshot/resolve only, and no consumer ever retired through
/// `dyn ToolRegistry`.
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

#[cfg(test)]
mod seam_tests {
    use super::*;

    /// A fake registry: proves ANY type satisfying the [`ToolRegistry`]
    /// trait wraps into the publication slot — a consumer registering
    /// tools resolves the slot and never needs the concrete registry
    /// type of the plugin that published it.
    struct FakeRegistry {
        tools: std::sync::Mutex<Vec<ToolDefinition>>,
    }

    impl ToolRegistry for FakeRegistry {
        fn register(&self, tool: Arc<dyn ToolImpl>) -> Result<Registration, Error> {
            let definition = tool.definition();
            self.tools
                .lock()
                .expect("fake registry lock")
                .push(definition);
            Ok(Registration {
                name: "fake/tool".to_owned(),
                generation: Generation(0),
            })
        }
        fn snapshot(&self) -> ToolSnapshot {
            ToolSnapshot {
                generation: Generation(1),
                version: 1,
                schemas: Vec::new(),
            }
        }
        fn resolve(&self, snapshot: &ToolSnapshot, _name: &str) -> Result<ResolvedTool, Error> {
            Err(Error::StaleGeneration {
                expected: snapshot.generation,
            })
        }
    }

    /// A fake executor: proves ANY type satisfying the [`ToolExecutor`]
    /// trait wraps into the publication slot — the driver settles
    /// batches through the seam without naming the native executor.
    struct FakeExecutor;

    impl ToolExecutor for FakeExecutor {
        fn execute(&self, batch: &ToolBatch, _now: crate::session::Timestamp) -> Vec<SettledCall> {
            batch
                .calls
                .iter()
                .map(|call| SettledCall {
                    call: call.call_id.clone(),
                    outcome: ToolOutcome::NotStarted,
                })
                .collect()
        }
    }

    #[test]
    fn fake_impls_satisfy_the_seams_and_wrap_into_the_slots() {
        let registry = ToolRegistrySlot {
            registry: Arc::new(FakeRegistry {
                tools: std::sync::Mutex::new(Vec::new()),
            }),
        };
        let name = NamespacedName {
            namespace: "fake".to_owned(),
            name: "tool".to_owned(),
        };
        let token = registry
            .registry
            .register(Arc::new(StubTool { name }))
            .expect("the fake accepts a registration through the seam");
        assert_eq!(token.name, "fake/tool");
        let _ = registry.registry.snapshot();
        drop(token);

        let batch = ToolBatch {
            agent: AgentId(uuid::Uuid::new_v4()),
            session: crate::session::SessionId(uuid::Uuid::new_v4()),
            step: (crate::session::TurnId(1), crate::session::StepId(1)),
            snapshot: registry.registry.snapshot(),
            calls: Vec::new(),
            cancellation: CancellationToken::new(),
        };
        let executor = ToolExecutorSlot {
            executor: Arc::new(FakeExecutor),
        };
        let settled = executor
            .executor
            .execute(&batch, crate::session::Timestamp(0));
        assert!(settled.is_empty(), "an empty batch settles empty");

        assert_eq!(
            <ToolRegistrySlot as cordis_core::Service>::NAME,
            <crate::service::ToolRegistry as cordis_core::Service>::NAME
        );
        assert_eq!(
            <ToolExecutorSlot as cordis_core::Service>::NAME,
            <crate::service::ToolExecutor as cordis_core::Service>::NAME
        );
    }

    /// Minimal tool impl backing the fake registration.
    struct StubTool {
        name: NamespacedName,
    }

    impl ToolImpl for StubTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::new(self.name.clone(), "stub", serde_json::json!({}))
        }
        fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
            ToolOutcome::NotStarted
        }
    }

    /// A fake policy: proves ANY type satisfying [`VerdictPolicy`] wraps
    /// into the publication slot and answers decide → seal → recheck
    /// through the seam — a self-gated tool never names the permission
    /// plugin's concrete service. Its seal is only current while
    /// `current` says so.
    struct FlippingPolicy {
        current: std::sync::atomic::AtomicBool,
    }

    impl VerdictPolicy for FlippingPolicy {
        fn decide(&self, tool: &NamespacedName) -> Decision {
            Decision::Ask {
                reason: format!("`{tool}` requires approval"),
            }
        }

        fn seal(&self, decision: Decision) -> SealedDecision {
            SealedDecision {
                decision,
                policy_revision: 7,
                rule_count: 1,
            }
        }

        fn still_current(&self, _sealed: &SealedDecision) -> bool {
            self.current.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[test]
    fn a_fake_verdict_policy_satisfies_the_seam_and_wraps_into_the_slot() {
        let slot = VerdictPolicySlot {
            policy: Arc::new(FlippingPolicy {
                current: std::sync::atomic::AtomicBool::new(true),
            }),
        };
        let tool = NamespacedName {
            namespace: "builtin".to_owned(),
            name: "run".to_owned(),
        };
        let sealed = slot.policy.seal(slot.policy.decide(&tool));
        assert!(
            matches!(sealed.decision, Decision::Ask { .. }),
            "the fake's decision reaches the caller through the slot"
        );
        assert!(
            slot.policy.still_current(&sealed),
            "current while unflipped"
        );
        assert_eq!(
            <VerdictPolicySlot as cordis_core::Service>::NAME,
            <crate::service::VerdictPolicyBridge as cordis_core::Service>::NAME,
            "the slot publishes under the catalogue's rendezvous name"
        );
    }

    /// A fake ceiling: proves ANY type satisfying [`ChildCeiling`] wraps
    /// into the publication slot and answers through it — the
    /// composition root wires the delegation ceiling from the slot and
    /// never names the policy plugin's concrete service.
    struct DenyAllCeiling;

    impl ChildCeiling for DenyAllCeiling {
        fn ceiling(&self, tool: &NamespacedName) -> GateVerdict {
            GateVerdict::Deny {
                reason: format!("`{tool}` is refused by the fake ceiling"),
            }
        }
    }

    #[test]
    fn a_fake_child_ceiling_satisfies_the_seam_and_wraps_into_the_slot() {
        let slot = ChildCeilingSlot {
            ceiling: Arc::new(DenyAllCeiling),
        };
        let tool = NamespacedName {
            namespace: "tool-subagent".to_owned(),
            name: "task".to_owned(),
        };
        assert!(
            matches!(slot.ceiling.ceiling(&tool), GateVerdict::Deny { .. }),
            "the fake's verdict reaches the caller through the slot"
        );
        assert_eq!(
            <ChildCeilingSlot as cordis_core::Service>::NAME,
            "prax/child-ceiling",
            "the seam owns the child-ceiling rendezvous name"
        );
    }
}
