//! Executor behavior: order, staleness, parallelism bound, exclusivity.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::error::Error;
use prax_contract::session::SessionId;
use prax_contract::tool::{
    NamespacedName, Scheduling, ToolBatch, ToolCallId, ToolContext, ToolOutcome, ToolRegistry,
};
use prax_tools::Hooks;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::{ToolDefinition, ToolImpl, ToolRegistryService};

struct SlowCounter(AtomicUsize);

impl ToolImpl for SlowCounter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "count".to_owned(),
            },
            "counts, slowly",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(50));
        ok("counted")
    }
}

struct Barrier(AtomicUsize);

impl ToolImpl for Barrier {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "solo".to_owned(),
            },
            "exclusive",
            serde_json::json!({ "type": "object" }),
        )
        .with_scheduling(Scheduling::Exclusive)
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        let seen = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(seen, 1, "exclusive tools must run alone");
        std::thread::sleep(std::time::Duration::from_millis(30));
        self.0.fetch_sub(1, Ordering::SeqCst);
        ok("solo done")
    }
}

fn ok(text: &str) -> ToolOutcome {
    ToolOutcome::Succeeded {
        value: serde_json::json!({}),
        content: vec![prax_contract::llm::ContentBlock::Text {
            text: text.to_owned(),
        }],
        provenance: prax_contract::tool::Provenance {
            provider: "t".to_owned(),
            operation: None,
            policy: None,
        },
    }
}

fn batch_with(names: &[(&str, u64)]) -> ToolBatch {
    ToolBatch {
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        session: SessionId(uuid::Uuid::new_v4()),
        step: (
            prax_contract::session::TurnId(1),
            prax_contract::session::StepId(1),
        ),
        snapshot: prax_contract::tool::ToolSnapshot {
            generation: prax_contract::tool::Generation(0),
            version: 1,
            schemas: vec![],
        },
        calls: names
            .iter()
            .map(|(name, index)| prax_contract::tool::ToolCall {
                call_id: ToolCallId(format!("call-{index}")),
                name: NamespacedName {
                    namespace: "t".to_owned(),
                    name: (*name).to_owned(),
                },
                arguments: serde_json::json!({}),
            })
            .collect(),
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

#[test]
fn results_come_back_in_model_order() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(SlowCounter(AtomicUsize::new(0))))
        .expect("registers");
    // Reverse-name workload: completion order != input order by timing.
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 4);
    let mut batch = batch_with(&[("count", 0), ("count", 1), ("count", 2)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    let ids: Vec<String> = settled.iter().map(|call| call.call.0.clone()).collect();
    assert_eq!(
        ids,
        vec!["call-0", "call-1", "call-2"],
        "model order preserved"
    );
}

#[test]
fn stale_snapshot_fails_the_whole_batch() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(SlowCounter(AtomicUsize::new(0))))
        .expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2);
    let mut batch = batch_with(&[("count", 0)]);
    batch.snapshot = prax_contract::tool::ToolSnapshot {
        generation: prax_contract::tool::Generation(999),
        version: 1,
        schemas: vec![],
    };
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1);
    assert!(
        matches!(settled[0].outcome, ToolOutcome::Failed { .. }),
        "stale snapshot must fail closed"
    );
}

#[test]
fn parallel_calls_all_run() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let registered: Arc<SlowCounter> = Arc::clone(&counter);
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 3);
    let mut batch = batch_with(&[("count", 0), ("count", 1), ("count", 2), ("count", 3)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 4);
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        4,
        "every call ran exactly once"
    );
}

#[test]
fn exclusive_tool_runs_alone() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let barrier = Arc::new(Barrier(AtomicUsize::new(0)));
    registry.register(barrier).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 4);
    let mut batch = batch_with(&[("solo", 0), ("solo", 1), ("solo", 2)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 3);
}

// ---------- executor-level policy gate (RED-TEAM HIGH) ----------
//
// The policy used to bind only `builtin/run`'s private guard chain, so
// any OTHER registered tool dispatched untouched — a Deny verdict was
// pure decoration for it. The executor now gates EVERY resolved call
// before dispatch.

use prax_contract::tool::{GateVerdict, PolicyGate};

/// A gate that answers every tool with one scripted verdict.
struct ScriptedGate(GateVerdict);

impl PolicyGate for ScriptedGate {
    fn gate(&self, _tool: &NamespacedName) -> GateVerdict {
        self.0.clone()
    }
}

/// A plain tool that declares its own approval chain.
struct Gated(AtomicUsize);

impl ToolImpl for Gated {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "gated".to_owned(),
            },
            "self-gated",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        ok("gated ran")
    }
    fn self_gated(&self) -> bool {
        true
    }
}

fn failure_message(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failed { error, .. } => error.to_string(),
        other => panic!("expected failure, got {other:?}"),
    }
}

#[test]
fn policy_deny_refuses_the_call_before_its_tool_runs() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let concrete: Arc<SlowCounter> = Arc::clone(&counter);
    let tool: Arc<dyn ToolImpl> = concrete;
    registry.register(tool).expect("registers");
    let executor = ToolExecutorService::new(
        Arc::clone(&registry),
        2,
        Arc::new(ScriptedGate(GateVerdict::Deny {
            reason: "no shell for you".to_owned(),
        })),
    );
    let mut batch = batch_with(&[("count", 0), ("count", 1)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(
        settled.len(),
        2,
        "refusals settle IN the batch — the model must see them, not lose calls"
    );
    for call in &settled {
        assert!(
            failure_message(&call.outcome).contains("no shell for you"),
            "the policy's own reason surfaces: {:?}",
            call.outcome
        );
    }
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "the denied tool never ran"
    );
}

#[test]
fn an_ask_verdict_refuses_tools_without_an_approval_path() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let concrete: Arc<SlowCounter> = Arc::clone(&counter);
    let tool: Arc<dyn ToolImpl> = concrete;
    registry.register(tool).expect("registers");
    let executor = ToolExecutorService::new(
        Arc::clone(&registry),
        2,
        Arc::new(ScriptedGate(GateVerdict::Ask)),
    );
    let mut batch = batch_with(&[("count", 0)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1);
    assert!(
        failure_message(&settled[0].outcome).contains("no approval path"),
        "refused closed, not silently run: {:?}",
        settled[0].outcome
    );
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "an ungated tool must NEVER run on an open ask"
    );
}

#[test]
fn an_ask_verdict_passes_through_to_self_gated_tools() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let gated = Arc::new(Gated(AtomicUsize::new(0)));
    let concrete: Arc<Gated> = Arc::clone(&gated);
    let tool: Arc<dyn ToolImpl> = concrete;
    registry.register(tool).expect("registers");
    let executor = ToolExecutorService::new(
        Arc::clone(&registry),
        2,
        Arc::new(ScriptedGate(GateVerdict::Ask)),
    );
    let mut batch = batch_with(&[("gated", 0)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1);
    assert!(
        matches!(settled[0].outcome, ToolOutcome::Succeeded { .. }),
        "a self-gated tool receives the ask and runs its own chain: {:?}",
        settled[0].outcome
    );
    assert_eq!(gated.0.load(Ordering::SeqCst), 1, "it actually ran");
}

// ---------- the per-call ToolContext carries the batch's own facts ----------

/// A tool that reports the context it was handed, so a test can see
/// exactly what the executor passed through.
struct ContextProbe;

impl ToolImpl for ContextProbe {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "probe".to_owned(),
            },
            "reports its ToolContext",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        ok("saw no context")
    }
    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        _arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        // Flip the token THROUGH the context: if this is the batch's own
        // token, the batch observes the flip afterwards; a token minted
        // per call would leave the batch's token live.
        let text = if ctx.cancellation.is_cancelled() {
            "saw an already-cancelled token"
        } else {
            ctx.cancellation.cancel();
            "saw a live token and cancelled it"
        };
        Some(ok(text))
    }
}

fn probe_text(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            other => panic!("no text block, got {other:?}"),
        },
        other => panic!("expected success, got {other:?}"),
    }
}

/// Regression: a context built with a FRESH token per call would
/// silently detach every tool from the caller's cancellation — the
/// batch's token must be the one the tool sees.
#[test]
fn executor_passes_batch_cancellation_into_the_tool_context() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(ContextProbe))
        .expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 1);
    let mut batch = batch_with(&[("probe", 0)]);
    batch.snapshot = registry.snapshot();
    let batch_token = batch.cancellation.clone();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1);
    let text = probe_text(&settled[0].outcome);
    assert!(
        text.contains("saw a live token and cancelled it"),
        "the tool must see the BATCH's token, got: {text}"
    );
    assert!(
        batch_token.is_cancelled(),
        "cancelling through the context flipped the BATCH token — a token \
         minted per call would have left it live"
    );
}

// ---------- the registry seam (audit V-07, consumer half) ----------
//
// The executor consumed the CONCRETE registry type, so a second registry
// implementation could never sit underneath it. It now consumes the
// contract trait (`prax_contract::tool::ToolRegistry`); this test drives
// it over a test-local FAKE — no `ToolRegistryService` anywhere — which
// is the proof that the dispatch side no longer needs the concrete type.

/// A test-local registry fake implementing ONLY the contract trait.
struct FakeSeamRegistry;

impl ToolRegistry for FakeSeamRegistry {
    fn register(
        &self,
        _tool: Arc<dyn ToolImpl>,
    ) -> Result<prax_contract::tool::Registration, prax_contract::error::Error> {
        Err(prax_contract::error::Error::Conflict {
            reason: prax_contract::error::SafeString("the fake registers nothing".to_owned()),
        })
    }

    fn snapshot(&self) -> prax_contract::tool::ToolSnapshot {
        prax_contract::tool::ToolSnapshot {
            generation: prax_contract::tool::Generation(1),
            version: 1,
            schemas: vec![],
        }
    }

    fn resolve(
        &self,
        _snapshot: &prax_contract::tool::ToolSnapshot,
        _name: &str,
    ) -> Result<prax_contract::tool::ResolvedTool, prax_contract::error::Error> {
        Ok(prax_contract::tool::ResolvedTool {
            definition: ToolDefinition::new(
                NamespacedName {
                    namespace: "fake".to_owned(),
                    name: "echo".to_owned(),
                },
                "served by the fake registry",
                serde_json::json!({ "type": "object" }),
            ),
            implementation: Arc::new(Echo),
        })
    }
}

/// The tool the fake registry serves.
struct Echo;

impl ToolImpl for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "fake".to_owned(),
                name: "echo".to_owned(),
            },
            "echoes",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, arguments: serde_json::Value) -> ToolOutcome {
        ok(&arguments.to_string())
    }
}

#[test]
fn the_executor_runs_over_a_fake_contract_registry() {
    // No concrete registry: the executor is built straight over the
    // contract trait object.
    let executor = ToolExecutorService::ungated(Arc::new(FakeSeamRegistry), 2);
    let mut batch = batch_with(&[("echo", 0)]);
    batch.snapshot = Arc::new(FakeSeamRegistry).snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the fake resolved the call");
    assert!(
        matches!(settled[0].outcome, ToolOutcome::Succeeded { .. }),
        "the fake's tool settled through the seam: {:?}",
        settled[0].outcome
    );
}

// ---------- the panic substitute names the panic (fix-taxonomy) ----------
//
// A panicked tool settles as an honest `Internal` failure — but
// serialization never carries the `Internal` cause, so an EMPTY content
// settled as "error: " with nothing. The panic reason is model-visible
// text, same as the registry-miss path.

/// A tool that always panics mid-run.
struct Panics;

impl ToolImpl for Panics {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "boom".to_owned(),
            },
            "panics on every call",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        panic!("the budget blew up: -17")
    }
}

/// The substituted settlement must carry the panic message in its
/// content Text block — the only channel serialization keeps.
#[test]
fn panicked_tool_content_names_the_panic() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    registry.register(Arc::new(Panics)).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2);
    let mut batch = batch_with(&[("boom", 0)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the panic still settles exactly once");
    let ToolOutcome::Failed { error, content } = &settled[0].outcome else {
        panic!(
            "expected the panic substitute, got {:?}",
            settled[0].outcome
        );
    };
    assert!(
        matches!(error, Error::Internal { .. }),
        "the settlement is an honest Internal: {error:?}"
    );
    let text = match content.first() {
        Some(prax_contract::llm::ContentBlock::Text { text }) => text,
        other => panic!("the panic substitute carries text, got {other:?}"),
    };
    assert!(
        text.contains("tool impl panicked: the budget blew up: -17"),
        "the panic reason is model-visible: {text:?}"
    );
}

// ---------- the exclusive barrier survives a panicking call ----------
//
// The barrier used to run its calls INLINE with no catch_unwind, so one
// panicking exclusive tool killed the whole batch, left the turn open,
// and resume then misread it as a crash artifact. The barrier is about
// parallelism, not survival: the panicking call settles the same honest
// Failed substitute as the parallel path, and the remaining calls
// CONTINUE sequentially.

/// An EXCLUSIVE tool that always panics mid-run.
struct ExclusivePanics;

impl ToolImpl for ExclusivePanics {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "boom-solo".to_owned(),
            },
            "exclusive and panics on every call",
            serde_json::json!({ "type": "object" }),
        )
        .with_scheduling(Scheduling::Exclusive)
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        panic!("the exclusive budget blew up: -17")
    }
}

#[test]
fn exclusive_panicking_tool_settles_failed_and_siblings_continue() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let registered: Arc<SlowCounter> = Arc::clone(&counter);
    registry.register(registered).expect("registers");
    registry
        .register(Arc::new(ExclusivePanics))
        .expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 4);
    // The exclusive call first, then a sibling: the batch takes the
    // barrier path, and the sibling must still run AFTER the panic.
    let mut batch = batch_with(&[("boom-solo", 0), ("count", 1)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(
        settled.len(),
        2,
        "the panic must not kill the batch — the sibling still settles"
    );
    let ToolOutcome::Failed { error, content } = &settled[0].outcome else {
        panic!(
            "the panicking exclusive call must settle Failed, got {:?}",
            settled[0].outcome
        );
    };
    assert!(
        matches!(error, Error::Internal { .. }),
        "the settlement is an honest Internal: {error:?}"
    );
    let text = match content.first() {
        Some(prax_contract::llm::ContentBlock::Text { text }) => text,
        other => panic!("the panic substitute carries text, got {other:?}"),
    };
    assert!(
        text.contains("tool impl panicked: the exclusive budget blew up: -17"),
        "the panic reason is model-visible: {text:?}"
    );
    assert!(
        matches!(settled[1].outcome, ToolOutcome::Succeeded { .. }),
        "the sibling ran after the panic and settled: {:?}",
        settled[1].outcome
    );
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        1,
        "the sibling call actually ran"
    );
}

// ---------- cancellation reaches every dispatch (RED-TEAM) ----------

/// A tool that cancels its own batch the moment it runs.
struct SelfCancelling {
    runs: Arc<AtomicUsize>,
    token: tokio_util::sync::CancellationToken,
}

impl ToolImpl for SelfCancelling {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "selfcancel".to_owned(),
            },
            "cancels its batch",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.token.cancel();
        ok("ran")
    }
}

/// RED-TEAM: the batch token reached the executor, but it never looked
/// at it between dispatches — a cancelled batch kept spawning every
/// remaining call, and a tool that only implements `invoke` (no token of
/// its own) ran to completion. A call the token cuts off now settles
/// cancelled, unrun, and still lands in the result — in model order.
#[test]
fn a_cancelled_batch_stops_dispatching_the_remaining_calls() {
    let registry: Arc<dyn prax_contract::tool::ToolRegistry> = Arc::new(ToolRegistryService::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let token = tokio_util::sync::CancellationToken::new();
    registry
        .register(Arc::new(SelfCancelling {
            runs: Arc::clone(&runs),
            token: token.clone(),
        }))
        .expect("registers");
    // One worker: the calls dispatch one after another, so whether the
    // executor re-checks the token before each dispatch is observable.
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 1);
    let mut batch = batch_with(&[("selfcancel", 0), ("selfcancel", 1), ("selfcancel", 2)]);
    batch.snapshot = registry.snapshot();
    batch.cancellation = token;
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));

    assert_eq!(
        settled
            .iter()
            .map(|call| call.call.0.as_str())
            .collect::<Vec<_>>(),
        vec!["call-0", "call-1", "call-2"],
        "every call still settles, in model order"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1, "only the first call ran");
    for call in &settled[1..] {
        assert!(
            matches!(
                &call.outcome,
                ToolOutcome::Failed {
                    error: prax_contract::error::Error::Cancelled { .. },
                    ..
                }
            ),
            "the cut-off call settles cancelled, got {:?}",
            call.outcome
        );
    }
}

/// The operator's hook boundary sits ON TOP of an allowed dispatch: a
/// `pre_tool` veto refuses the call with the hook's own expanded output
/// and the tool never dispatches. (Formerly pinned through the deleted
/// plugin path; identical assertions over the direct construction.)
#[test]
fn the_operators_pre_hook_veto_refuses_the_dispatch() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let concrete: Arc<SlowCounter> = Arc::clone(&counter);
    let tool: Arc<dyn ToolImpl> = concrete;
    registry.register(tool).expect("registers");
    let executor = ToolExecutorService::new(
        Arc::clone(&registry),
        2,
        Arc::new(ScriptedGate(GateVerdict::Allow)),
    )
    .with_hooks(Hooks {
        pre_tool: vec!["echo operator-veto >&2; exit 7".to_owned()],
        post_tool: Vec::new(),
    });
    let mut batch = batch_with(&[("count", 0)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the refusal settles in the batch");
    match &settled[0].outcome {
        ToolOutcome::Failed { error, content } => {
            assert!(
                matches!(error, Error::SecurityDenied { .. }),
                "the hook refusal is a security denial: {error:?}"
            );
            assert!(
                content.iter().any(|block| matches!(
                    block,
                    prax_contract::llm::ContentBlock::Text { text }
                        if text.contains("operator-veto")
                )),
                "the hook's own output is the refusal reason: {content:?}"
            );
        }
        other => panic!("the pre-hook veto must refuse the call, got {other:?}"),
    }
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "the vetoed tool never dispatched"
    );
}
