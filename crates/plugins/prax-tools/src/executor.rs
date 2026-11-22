//! Batch execution: bounded parallel, exclusive barriers, model order.

use std::sync::Arc;

use crate::registry::ToolRegistryService;
use prax_contract::error::{Error, PolicyRef};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{SessionId, Timestamp};
use prax_contract::tool::{
    GateVerdict, PolicyGate, Scheduling, ToolBatch, ToolCallId, ToolImpl, ToolOutcome,
};

/// One settled call, in model order.
#[derive(Debug, Clone, PartialEq)]
pub struct SettledCall {
    /// The model's call id.
    pub call: ToolCallId,
    /// How it settled.
    pub outcome: ToolOutcome,
}

/// The executor service (`prax/tool-executor`): validates every call
/// through the frozen snapshot, runs parallel-safe calls in a bounded
/// pool, runs exclusive calls as barriers, and returns results in **model
/// order** regardless of completion order.
pub struct ToolExecutorService {
    registry: Arc<ToolRegistryService>,
    max_parallel: usize,
    /// The pre-dispatch policy boundary (RED-TEAM HIGH: the policy used
    /// to be enforced only inside `builtin/run`'s own guard chain — any
    /// other registered tool dispatched untouched, so a policy Deny for
    /// e.g. an mcp tool was pure decoration). `None` only in bare test
    /// rigs that mount no policy at all.
    gate: Option<Arc<dyn PolicyGate>>,
}

impl std::fmt::Debug for ToolExecutorService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolExecutorService")
            .field("max_parallel", &self.max_parallel)
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for ToolExecutorService {
    const NAME: &'static str = <prax_contract::service::ToolExecutor as cordis_core::Service>::NAME;
}

impl ToolExecutorService {
    /// Build over the registry and checkpoint stack.
    #[must_use]
    pub fn new(registry: Arc<ToolRegistryService>, max_parallel: usize) -> Self {
        Self {
            registry,
            max_parallel: max_parallel.max(1),
            gate: None,
        }
    }

    /// Like [`new`](Self::new) with the executor-level policy gate set:
    /// every resolved call is checked against it BEFORE its tool runs.
    #[must_use]
    pub fn with_gate(
        registry: Arc<ToolRegistryService>,
        max_parallel: usize,
        gate: Arc<dyn PolicyGate>,
    ) -> Self {
        Self {
            registry,
            max_parallel: max_parallel.max(1),
            gate: Some(gate),
        }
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
        type Resolved = (
            ToolCallId,
            Result<crate::registry::ResolvedTool, prax_contract::error::Error>,
            serde_json::Value,
        );
        let mut resolved: Vec<Resolved> = batch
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
        // now, before any dispatch. `Ask` verdicts pass through only to
        // tools that run their own approval chain (`self_gated`);
        // anything else asked-or-denied is refused closed here.
        if let Some(gate) = &self.gate {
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
                }
            });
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

        if mode == Scheduling::Exclusive {
            {
                // A barrier: nothing else from this batch runs alongside.
                let session = SessionId(batch.session.0);
                for (call, tool, arguments) in resolved {
                    results.push((call, Self::run_one(tool, arguments, &session, now)));
                }
            }
        } else {
            {
                // Bounded parallel pool over parallel-safe calls. Threads
                // get the session id by value, never a batch reference.
                let session = SessionId(batch.session.0);
                let chunks: Vec<Vec<Resolved>> = resolved
                    .into_iter()
                    .collect::<Vec<_>>()
                    .chunks(self.max_parallel)
                    .map(<[Resolved]>::to_vec)
                    .collect();
                for chunk in chunks {
                    let handles: Vec<_> = chunk
                        .into_iter()
                        .map(|(call, tool, arguments)| {
                            let session = session.clone();
                            // RT-3 (red-team): the call id used to move
                            // INTO the thread, so a panic lost it — the
                            // substituted result never matched the
                            // model-order filter and STILL vanished.
                            // The id stays outside; only the inputs
                            // move.
                            (
                                call,
                                std::thread::spawn(move || {
                                    Self::run_one(tool, arguments, &session, now)
                                }),
                            )
                        })
                        .collect();
                    for (call, handle) in handles {
                        // ATTACK (hunt): a panicked tool impl silently
                        // vanished from the settled list — the model saw
                        // nothing. Substitute an honest Failed outcome.
                        let settled = match handle.join() {
                            Ok(outcome) => vec![SettledCall { call, outcome }],
                            Err(panic) => {
                                // ATTACK (hunt): a panicked tool impl used to
                                // VANISH — no result, nothing for the model.
                                // Substitute an honest failed settlement.
                                let message = panic
                                    .downcast_ref::<&str>()
                                    .map(|s| (*s).to_owned())
                                    .or_else(|| panic.downcast_ref::<String>().cloned())
                                    .unwrap_or_else(|| "tool panicked".to_owned());
                                vec![SettledCall {
                                    call,
                                    outcome: ToolOutcome::Failed {
                                        error: Error::Internal {
                                            cause: Arc::new(std::io::Error::other(format!(
                                                "tool impl panicked: {message}"
                                            ))),
                                        },
                                        content: vec![],
                                    },
                                }]
                            }
                        };
                        results.extend(settled.into_iter().map(|sc| (sc.call, sc.outcome)));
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

    fn run_one(
        tool: Result<crate::registry::ResolvedTool, prax_contract::error::Error>,
        arguments: serde_json::Value,
        session: &prax_contract::session::SessionId,
        _now: Timestamp,
    ) -> ToolOutcome {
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
        // Session-aware tools (bash) own their ledger transaction; plain
        // tools run directly. Both paths settle exactly once.
        if let Some(outcome) = tool.implementation.invoke_with_session(session, &arguments) {
            return outcome;
        }
        tool.implementation.invoke(arguments)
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
