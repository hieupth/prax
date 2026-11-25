//! Plugin-path gate wiring. The plugin must NEVER publish an ungated
//! executor: it hands the service a live runtime handle and the gate
//! resolves at EXECUTE time — so a gate mounted after the executor
//! plugin applies still binds (the shipped boot's real ordering), and
//! a boot that mounts no policy refuses every call CLOSED.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{Context, Plugin as _};
use prax_contract::error::Error;
use prax_contract::session::SessionId;
use prax_contract::tool::{
    GateVerdict, NamespacedName, PolicyGate, PolicyGateService, ToolBatch, ToolCallId,
    ToolExecutorSlot, ToolOutcome, ToolRegistry, ToolRegistrySlot,
};
use prax_tools::Hooks;
use prax_tools::executor_plugin::ToolExecutorPlugin;
use prax_tools::registry::{ToolDefinition, ToolImpl, ToolRegistryService};

/// A plain tool that counts every run, so a test can prove a refused
/// call never dispatched.
struct Counting(AtomicUsize);

impl ToolImpl for Counting {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "t".to_owned(),
                name: "count".to_owned(),
            },
            "counts its runs",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::Succeeded {
            value: serde_json::json!({}),
            content: vec![prax_contract::llm::ContentBlock::Text {
                text: "ran".to_owned(),
            }],
            provenance: prax_contract::tool::Provenance {
                provider: "t".to_owned(),
                operation: None,
                policy: None,
            },
        }
    }
}

/// A gate that denies everything, with its own client-safe reason.
struct AlwaysDeny;

impl PolicyGate for AlwaysDeny {
    fn gate(&self, _tool: &NamespacedName) -> GateVerdict {
        GateVerdict::Deny {
            reason: "scripted deny".to_owned(),
        }
    }
}

/// A gate that allows everything — the hook boundary must sit ON TOP
/// of an allowed dispatch, never behind it.
struct AlwaysAllow;

impl PolicyGate for AlwaysAllow {
    fn gate(&self, _tool: &NamespacedName) -> GateVerdict {
        GateVerdict::Allow
    }
}

/// One batch with a single call to the counting tool.
fn counting_batch(registry: &Arc<dyn ToolRegistry>) -> ToolBatch {
    ToolBatch {
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        session: SessionId(uuid::Uuid::new_v4()),
        step: (
            prax_contract::session::TurnId(1),
            prax_contract::session::StepId(1),
        ),
        snapshot: registry.snapshot(),
        calls: vec![prax_contract::tool::ToolCall {
            call_id: ToolCallId("call-0".to_owned()),
            name: NamespacedName {
                namespace: "t".to_owned(),
                name: "count".to_owned(),
            },
            arguments: serde_json::json!({}),
        }],
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

/// The plugin applied against a context that carries only the registry
/// slot — no policy in the picture — plus the tool registered.
async fn plugin_applied_with(
    gate: Option<PolicyGateService>,
    hooks: Option<Hooks>,
) -> (Context, Arc<Counting>, Arc<dyn ToolRegistry>) {
    let ctx = Context::new();
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    // Move-and-coerce: the unsizing step needs the concrete type named
    // first (the same discipline the user-sim rig documents).
    let registered: Arc<Counting> = Arc::clone(&counter);
    let registered: Arc<dyn ToolImpl> = registered;
    registry.register(registered).expect("registers");
    let _seat = ctx
        .provide(Arc::new(ToolRegistrySlot {
            registry: Arc::clone(&registry),
        }))
        .expect("provide registry slot");
    if let Some(gate) = gate {
        let _seat = ctx.provide(Arc::new(gate)).expect("provide gate");
    }
    let mut plugin = ToolExecutorPlugin::new(2);
    if let Some(hooks) = hooks {
        plugin = plugin.with_hooks(hooks);
    }
    let input = plugin.prepare(()).expect("infallible prepare");
    plugin
        .apply(ctx.clone(), &input)
        .await
        .expect("plugin applies");
    (ctx, counter, registry)
}

/// The exact defect this file pins: the permission plugin publishes
/// the gate AFTER the executor plugin applies (the shipped profile
/// spawns the executor first). A gate resolved at APPLY time misses
/// it; the executor must resolve at EXECUTE time instead.
#[tokio::test]
async fn a_gate_published_after_the_executor_still_gates_dispatch() {
    let (ctx, counter, registry) = plugin_applied_with(None, None).await;
    // The permission plugin's turn: publish the gate now, after the
    // executor is already mounted.
    let _gate = ctx
        .provide(Arc::new(PolicyGateService {
            gate: Arc::new(AlwaysDeny),
        }))
        .expect("provide the gate late");
    let slot = ctx
        .try_service::<ToolExecutorSlot>()
        .expect("executor slot resolves");
    let batch = counting_batch(&registry);
    let settled = slot
        .executor
        .execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the refusal settles in the batch");
    match &settled[0].outcome {
        ToolOutcome::Failed { error, content } => {
            assert!(
                matches!(error, Error::SecurityDenied { .. }),
                "refused as a policy denial: {error:?}"
            );
            assert!(
                content.iter().any(|block| match block {
                    prax_contract::llm::ContentBlock::Text { text } => {
                        text.contains("scripted deny")
                    }
                    _ => false,
                }),
                "the gate's own reason surfaces to the model: {content:?}"
            );
        }
        other => panic!("the late gate must refuse the call, got {other:?}"),
    }
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "the denied tool never ran"
    );
}

/// A boot that mounts no policy at all must refuse every call CLOSED
/// through the plugin path — the executor is the policy boundary, so
/// its absence is a refusal, never an ungated mode.
#[tokio::test]
async fn executor_without_gate_refuses_closed_through_the_plugin_path() {
    let (ctx, counter, registry) = plugin_applied_with(None, None).await;
    let slot = ctx
        .try_service::<ToolExecutorSlot>()
        .expect("executor slot resolves");
    let batch = counting_batch(&registry);
    let settled = slot
        .executor
        .execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the refusal settles in the batch");
    match &settled[0].outcome {
        ToolOutcome::Failed { error, content } => {
            assert!(
                matches!(error, Error::SecurityDenied { .. }),
                "the no-policy refusal is a SecurityDenied: {error:?}"
            );
            assert!(
                content.iter().any(|block| match block {
                    prax_contract::llm::ContentBlock::Text { text } => {
                        text.contains("no policy gate is mounted")
                    }
                    _ => false,
                }),
                "the refusal names the missing policy: {content:?}"
            );
        }
        other => panic!("an ungated plugin executor must refuse, got {other:?}"),
    }
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "nothing ran without a policy"
    );
}

/// RED (pc4-hooks): the plugin accepted a hook config but `prepare`
/// never carried it into the input and `apply` never chained it onto
/// the service — the published executor stayed hook-less, so an
/// operator veto silently never ran. Through the plugin path
/// (prepare → apply → resolve the CONTRACT slot) under an allowing
/// gate: a `pre_tool` veto refuses the call and the tool never
/// dispatches. Red on the resumed tree: the call succeeded.
#[tokio::test]
async fn the_plugin_carries_the_operators_hooks_onto_the_executor() {
    let (ctx, counter, registry) = plugin_applied_with(
        Some(PolicyGateService {
            gate: Arc::new(AlwaysAllow),
        }),
        Some(Hooks {
            pre_tool: vec!["echo operator-veto >&2; exit 7".to_owned()],
            post_tool: Vec::new(),
        }),
    )
    .await;
    let slot = ctx
        .try_service::<ToolExecutorSlot>()
        .expect("executor slot resolves");
    let batch = counting_batch(&registry);
    let settled = slot
        .executor
        .execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1, "the refusal settles in the batch");
    match &settled[0].outcome {
        ToolOutcome::Failed { error, content } => {
            assert!(
                matches!(error, Error::SecurityDenied { .. }),
                "the hook refusal is a security denial: {error:?}"
            );
            assert!(
                content.iter().any(|block| match block {
                    prax_contract::llm::ContentBlock::Text { text } => {
                        text.contains("operator-veto")
                    }
                    _ => false,
                }),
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
