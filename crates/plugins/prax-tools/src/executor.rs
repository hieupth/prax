//! Batch execution: bounded parallel, exclusive barriers, model order.

use std::sync::Arc;

use cordis_core::Context;
use prax_contract::error::{CancelCause, Error, PolicyRef};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, Timestamp};
use prax_contract::tool::{
    GateVerdict, PolicyGate, PolicyGateService, ResolvedTool, Scheduling, ToolBatch, ToolCallId,
    ToolContext, ToolExecutor, ToolOutcome, ToolRegistry,
};

use crate::hooks::{HookFacts, Hooks};

/// One settled call, in model order — CONTRACT-owned so the driver
/// settles through the executor seam without naming this crate
/// (`prax_contract::tool::SettledCall`; re-exported here so every
/// existing import path keeps working).
pub use prax_contract::tool::SettledCall;

/// One resolved call in flight: the model's call id, the registry's
/// answer, the raw arguments.
type ResolvedCall = (ToolCallId, Result<ResolvedTool, Error>, serde_json::Value);

/// The fail-closed refusal when no policy gate is mounted: the plugin
/// path cannot distinguish "no policy yet" from "no policy ever", so
/// absence refuses.
const NO_POLICY_GATE_MOUNTED: &str =
    "no policy gate is mounted in this stack; every tool call is refused";

/// Where the executor-level policy gate comes from. The distinction is
/// load-bearing: an executor the PLUGIN publishes must never run
/// ungated, while bare test rigs construct the service directly with
/// no policy in the picture.
#[derive(Clone)]
enum GateSource {
    /// Explicit construction without a gate ([`new`]): bare test rigs
    /// that mount no policy at all dispatch ungated. The plugin path
    /// never selects this.
    ///
    /// [`new`]: ToolExecutorService::new
    Ungated,
    /// A gate resolved once at construction ([`with_gate`]).
    ///
    /// [`with_gate`]: ToolExecutorService::with_gate
    Fixed(Arc<dyn PolicyGate>),
    /// Resolved from the live runtime at EVERY execute
    /// ([`with_context_gate`]): the plugin publishes with this, so a
    /// gate mounted after the executor plugin applies still binds (the
    /// shipped boot's real ordering), and a boot that mounts no policy
    /// refuses every call CLOSED.
    ///
    /// [`with_context_gate`]: ToolExecutorService::with_context_gate
    FromContext(Context),
}

/// The executor service (`prax/tool-executor`): validates every call
/// through the frozen snapshot, runs parallel-safe calls in a bounded
/// pool, runs exclusive calls as barriers, and returns results in **model
/// order** regardless of completion order.
pub struct ToolExecutorService {
    /// The registry seam the batch resolves through: the CONTRACT
    /// trait, so this executor accepts any registry implementation,
    /// not only this crate's concrete one.
    registry: Arc<dyn ToolRegistry>,
    max_parallel: usize,
    /// The pre-dispatch policy boundary (RED-TEAM HIGH: the policy used
    /// to be enforced only inside `builtin/run`'s own guard chain — any
    /// other registered tool dispatched untouched, so a policy Deny for
    /// e.g. an mcp tool was pure decoration). Where it resolves from,
    /// and what happens when it cannot, is the [`GateSource`] story.
    gate_source: GateSource,
    /// The operator's hooks (`prax.toml [hooks]`), shared by every
    /// dispatch. `None` — the bare-test-rig and hook-less boot — leaves
    /// `run_one` byte-identical to the hook-less executor.
    hooks: Option<Arc<Hooks>>,
}

impl std::fmt::Debug for ToolExecutorService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolExecutorService")
            .field("max_parallel", &self.max_parallel)
            .field("hooks", &self.hooks.is_some())
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for ToolExecutorService {
    const NAME: &'static str = <prax_contract::service::ToolExecutor as cordis_core::Service>::NAME;
}

impl ToolExecutorService {
    /// Build over the registry seam and parallelism bound, UNGATED.
    /// Bare test rigs only: this is the explicit-construction path for
    /// code that mounts no policy at all. The plugin never uses it —
    /// see [`with_context_gate`](Self::with_context_gate).
    #[must_use]
    pub fn new(registry: Arc<dyn ToolRegistry>, max_parallel: usize) -> Self {
        Self {
            registry,
            max_parallel: max_parallel.max(1),
            gate_source: GateSource::Ungated,
            hooks: None,
        }
    }

    /// Like [`new`](Self::new) with the executor-level policy gate set:
    /// every resolved call is checked against it BEFORE its tool runs.
    #[must_use]
    pub fn with_gate(
        registry: Arc<dyn ToolRegistry>,
        max_parallel: usize,
        gate: Arc<dyn PolicyGate>,
    ) -> Self {
        Self {
            registry,
            max_parallel: max_parallel.max(1),
            gate_source: GateSource::Fixed(gate),
            hooks: None,
        }
    }

    /// The plugin-path constructor: the gate resolves from `ctx` at
    /// EVERY execute, not once at publication. Two properties this
    /// buys (both red-team findings):
    ///
    /// - a gate mounted AFTER the executor plugin applies still binds —
    ///   the shipped boot spawns the executor before the permission
    ///   plugin, so an apply-time lookup missed it and every shipped
    ///   boot ran ungated;
    /// - a boot that mounts no policy refuses every call CLOSED: the
    ///   executor is the policy boundary, so its absence is a refusal,
    ///   never an ungated mode.
    #[must_use]
    pub fn with_context_gate(
        registry: Arc<dyn ToolRegistry>,
        max_parallel: usize,
        ctx: Context,
    ) -> Self {
        Self {
            registry,
            max_parallel: max_parallel.max(1),
            gate_source: GateSource::FromContext(ctx),
            hooks: None,
        }
    }

    /// Carry the operator's hooks onto the executor: `pre_tool` runs
    /// before every dispatch — a non-zero exit (or a budget kill)
    /// refuses the call with the hook's output as the reason — and
    /// `post_tool` runs after every settlement, its failures logged and
    /// never altering the outcome.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = Some(Arc::new(hooks));
        self
    }

    /// Execute one batch. The snapshot must be current at resolve time
    /// (stale ⇒ the call fails closed). Every invocation goes through
    /// Session-aware paths (tools that override
    /// [`ToolImpl::invoke_with_session`]) when the tool supports them;
    /// plain [`ToolImpl::invoke`] otherwise.
    ///
    /// [`ToolImpl::invoke_with_session`]: crate::registry::ToolImpl::invoke_with_session
    /// [`ToolImpl::invoke`]: crate::registry::ToolImpl::invoke
    ///
    /// # Panics
    ///
    /// Panics if an internal lock is poisoned.
    pub fn execute(&self, batch: &ToolBatch, now: Timestamp) -> Vec<SettledCall> {
        // Resolve everything first: a stale snapshot fails the whole
        // batch honestly rather than half-dispatching.
        let mut resolved: Vec<ResolvedCall> = batch
            .calls
            .iter()
            .map(|call| {
                let resolved = self
                    .registry
                    .resolve(&batch.snapshot, &call.name.to_string());
                (call.call_id.clone(), resolved, call.arguments.clone())
            })
            .collect();

        let mut results: Vec<(ToolCallId, ToolOutcome)> = Vec::with_capacity(resolved.len());

        // Executor-level policy gate (RED-TEAM HIGH): the policy used to
        // bind only `builtin/run`'s private guard chain, so any other
        // registered tool dispatched untouched — a Deny verdict was pure
        // decoration for it. EVERY resolved call passes this boundary
        // before any dispatch — and through the plugin path the gate
        // resolves HERE, per execute, from the live runtime: a gate
        // mounted after the executor applies still binds, and a boot
        // with no policy at all refuses closed.
        match &self.gate_source {
            GateSource::Ungated => {}
            GateSource::Fixed(gate) => Self::gate_resolved(gate, &mut resolved, &mut results),
            GateSource::FromContext(ctx) => match ctx.try_service::<PolicyGateService>() {
                Ok(slot) => Self::gate_resolved(&slot.gate, &mut resolved, &mut results),
                Err(_) => {
                    for (call, _, _) in resolved.drain(..) {
                        results.push((call, policy_refused(NO_POLICY_GATE_MOUNTED)));
                    }
                }
            },
        }

        // ATTACK (hunt, high): the mode came from `resolved.first()`
        // only — a batch [parallel, exclusive] ran the exclusive call
        // on a worker thread alongside the others, violating the
        // barrier contract. Any Exclusive call in the batch forces the
        // sequential barrier path.
        let mode = resolved
            .iter()
            .filter_map(|(_, tool, _)| tool.as_ref().ok())
            .map(|tool| tool.definition.scheduling)
            .find(|s| *s == Scheduling::Exclusive)
            .unwrap_or(Scheduling::Parallel);

        // The operator's hooks, shared by every dispatch of this batch
        // (worker threads get an `Arc` clone, never a borrow).
        let hooks = self.hooks.clone();

        if mode == Scheduling::Exclusive {
            {
                // A barrier: nothing else from this batch runs alongside.
                // The barrier is about PARALLELISM, not survival: a
                // panicking exclusive call settles the same honest Failed
                // substitute the parallel path uses, and the remaining
                // calls CONTINUE sequentially. Running the barrier inline
                // with no catch let one panicking tool kill the whole
                // batch and leave the turn open — for resume to misread
                // as a crash artifact — which buys nothing the barrier
                // contract asked for.
                for (call, tool, arguments) in resolved {
                    let ctx = Self::context_for(batch);
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        Self::run_one(hooks.as_deref(), tool, arguments, &ctx, now)
                    }))
                    .unwrap_or_else(|panic| panicked_settlement(&panic_message(&panic)));
                    results.push((call, outcome));
                }
            }
        } else {
            {
                // Bounded parallel pool over parallel-safe calls. Threads
                // get the context by value, never a batch reference.
                let chunks: Vec<Vec<ResolvedCall>> = resolved
                    .into_iter()
                    .collect::<Vec<_>>()
                    .chunks(self.max_parallel)
                    .map(<[ResolvedCall]>::to_vec)
                    .collect();
                for chunk in chunks {
                    let handles: Vec<_> = chunk
                        .into_iter()
                        .map(|(call, tool, arguments)| {
                            // RT-3 (red-team): the call id used to move
                            // INTO the thread, so a panic lost it — the
                            // substituted result never matched the
                            // model-order filter and STILL vanished.
                            // The id stays outside; only the inputs
                            // move.
                            let ctx = Self::context_for(batch);
                            let hooks = hooks.clone();
                            (
                                call,
                                std::thread::spawn(move || {
                                    Self::run_one(hooks.as_deref(), tool, arguments, &ctx, now)
                                }),
                            )
                        })
                        .collect();
                    for (call, handle) in handles {
                        // ATTACK (hunt): a panicked tool impl silently
                        // vanished from the settled list — the model saw
                        // nothing. Substitute an honest Failed outcome.
                        let outcome = match handle.join() {
                            Ok(outcome) => outcome,
                            Err(panic) => panicked_settlement(&panic_message(&panic)),
                        };
                        results.push((call, outcome));
                    }
                }
            }
        }

        // Results in model order (the input order), not completion order.
        let mut ordered = Vec::with_capacity(results.len());
        for call in &batch.calls {
            if let Some(position) = results.iter().position(|(id, _)| *id == call.call_id) {
                let (_, outcome) = results.remove(position);
                ordered.push(SettledCall {
                    call: call.call_id.clone(),
                    outcome,
                });
            }
        }
        ordered
    }

    /// The registry's current snapshot (test support; the loop takes its
    /// own snapshots in production).
    #[must_use]
    pub fn snapshot_for_tests(&self) -> prax_contract::tool::ToolSnapshot {
        self.registry.snapshot()
    }

    /// The per-call context, built FROM the batch: session, agent and
    /// cancellation are the batch's own — the context never invents
    /// them (a fresh token here would silently detach the tool from
    /// the caller's cancellation).
    fn context_for(batch: &ToolBatch) -> ToolContext {
        ToolContext {
            session: SessionId(batch.session.0),
            agent: AgentId(batch.agent.0),
            cancellation: batch.cancellation.clone(),
        }
    }

    fn run_one(
        hooks: Option<&Hooks>,
        tool: Result<ResolvedTool, Error>,
        arguments: serde_json::Value,
        ctx: &ToolContext,
        _now: Timestamp,
    ) -> ToolOutcome {
        // RED-TEAM: the batch token reached the executor but it never
        // looked at it between dispatches — a cancelled batch kept
        // spawning every remaining call, and tools that only implement
        // `invoke` (no token of their own) ran to completion. Checked
        // here, on the one path every call takes.
        if ctx.cancellation.is_cancelled() {
            return cancelled_before_dispatch();
        }
        let tool = match tool {
            Ok(tool) => tool,
            // RT-7 (red-team): an empty content made an unknown/failed
            // resolution a silent dead end for the model — say what
            // happened and what tools exist.
            Err(error) => {
                let message = format!("tool unavailable: {error}");
                return ToolOutcome::Failed {
                    error,
                    content: vec![prax_contract::llm::ContentBlock::Text { text: message }],
                };
            }
        };
        // The operator's hook boundary, around the ONE dispatch every
        // call takes: `pre_tool` vetoes before anything runs (fail
        // closed, the hook's output is the refusal reason), `post_tool`
        // observes after settlement without touching the outcome. A
        // cancelled call and a failed resolution never dispatch, so no
        // hook observes them.
        if let Some(hooks) = hooks {
            let tool_name = tool.definition.name.to_string();
            let session = ctx.session.0.to_string();
            let args_json = arguments.to_string();
            let facts = HookFacts {
                tool: &tool_name,
                session: &session,
                args_json: &args_json,
            };
            if let Some(reason) = crate::hooks::run_pre(hooks, &facts) {
                return policy_refused(&reason);
            }
            let outcome = Self::dispatch(&tool, ctx, arguments);
            crate::hooks::run_post(hooks, &facts);
            return outcome;
        }
        Self::dispatch(&tool, ctx, arguments)
    }

    /// The tool's own invocation: session-aware tools (bash, task) own
    /// their ledger transaction; plain tools run directly. Both paths
    /// settle exactly once.
    fn dispatch(
        tool: &ResolvedTool,
        ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> ToolOutcome {
        if let Some(outcome) = tool.implementation.invoke_with_session(ctx, &arguments) {
            return outcome;
        }
        tool.implementation.invoke(arguments)
    }

    /// The gate pass over one batch's resolved calls: allowed calls
    /// stay, asked-or-denied calls settle refused and are dropped from
    /// dispatch. `Ask` verdicts pass through only to tools that run
    /// their own approval chain (`self_gated`); anything else
    /// asked-or-denied is refused closed here. Registry misses pass
    /// through too — they settle as their own honest failure below,
    /// before any dispatch.
    fn gate_resolved(
        gate: &Arc<dyn PolicyGate>,
        resolved: &mut Vec<ResolvedCall>,
        results: &mut Vec<(ToolCallId, ToolOutcome)>,
    ) {
        resolved.retain(|(call, tool, _)| {
            let Ok(tool) = tool.as_ref() else {
                // Registry miss: settles as its own honest failure below.
                return true;
            };
            match gate.gate(&tool.definition.name) {
                GateVerdict::Allow => true,
                GateVerdict::Ask => {
                    if tool.implementation.self_gated() {
                        // The tool's own chain asks through the
                        // approval seam and revalidates at dispatch.
                        true
                    } else {
                        let reason = "the policy requires approval for \
                                      this tool, and it provides no \
                                      approval path";
                        results.push((call.clone(), policy_refused(reason)));
                        false
                    }
                }
                GateVerdict::Deny { reason } => {
                    results.push((call.clone(), policy_refused(&reason)));
                    false
                }
                // A verdict kind of an unknown shape refuses closed:
                // an unfamiliar policy answer must never open the
                // door (same direction as `run`'s own guard chain).
                _ => {
                    let reason = "policy verdict of an unknown kind";
                    results.push((call.clone(), policy_refused(reason)));
                    false
                }
            }
        });
    }
}

/// The concrete executor AS the contract seam: the driver dispatches
/// through `prax_contract::tool::ToolExecutor`, so it never names this
/// type (the plugin publishes the `ToolExecutorSlot` wrapper instead).
impl ToolExecutor for ToolExecutorService {
    fn execute(&self, batch: &ToolBatch, now: Timestamp) -> Vec<SettledCall> {
        ToolExecutorService::execute(self, batch, now)
    }
}

/// A call the batch cancellation cut off before it dispatched: nothing
/// ran, so this is an ordinary cancelled settlement — every call still
/// settles exactly once, in model order.
fn cancelled_before_dispatch() -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::Cancelled {
            cause: CancelCause::Requested,
        },
        content: vec![ContentBlock::Text {
            text: "cancelled before dispatch; nothing ran".to_owned(),
        }],
    }
}

/// The executor-level policy refusal: the call never reached its tool,
/// and the reason is the policy's own client-safe wording.
fn policy_refused(reason: &str) -> ToolOutcome {
    ToolOutcome::Failed {
        error: Error::SecurityDenied {
            policy: PolicyRef(reason.to_owned()),
        },
        content: vec![ContentBlock::Text {
            text: reason.to_owned(),
        }],
    }
}

/// The panic payload's own message, whatever shape it arrived in. The
/// parameter stays the `Box`: downcasting through a
/// `&Box<dyn Any + Send>` → `&(dyn Any + Send)` coercion misbehaves on
/// this toolchain (rustc 1.100 — the coerced vtable stops matching the
/// payload, so every `downcast_ref` silently misses and the message
/// collapses to the fallback), while the identical downcast on the Box
/// itself works for every payload shape.
fn panic_message(panic: &std::boxed::Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "tool panicked".to_owned())
}

/// The honest settlement for a panicking tool impl: an `Internal`
/// failure whose reason is model-visible TEXT — serialization never
/// carries the `Internal` cause, so an empty content would settle as
/// "error: " with nothing (same shape as the registry-miss settlement).
fn panicked_settlement(message: &str) -> ToolOutcome {
    let detail = format!("tool impl panicked: {message}");
    ToolOutcome::Failed {
        error: Error::Internal {
            cause: Arc::new(std::io::Error::other(detail.clone())),
        },
        content: vec![ContentBlock::Text { text: detail }],
    }
}
