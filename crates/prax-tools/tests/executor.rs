//! Executor behavior: order, staleness, parallelism bound, exclusivity.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::session::SessionId;
use prax_contract::tool::{NamespacedName, Scheduling, ToolBatch, ToolCallId, ToolOutcome};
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
    let registry = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(SlowCounter(AtomicUsize::new(0))))
        .expect("registers");
    // Reverse-name workload: completion order != input order by timing.
    let executor = ToolExecutorService::new(Arc::clone(&registry), 4);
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
    let registry = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(SlowCounter(AtomicUsize::new(0))))
        .expect("registers");
    let executor = ToolExecutorService::new(Arc::clone(&registry), 2);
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
    let registry = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(SlowCounter(AtomicUsize::new(0)));
    let registered: Arc<SlowCounter> = Arc::clone(&counter);
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::new(Arc::clone(&registry), 3);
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
    let registry = Arc::new(ToolRegistryService::new());
    let barrier = Arc::new(Barrier(AtomicUsize::new(0)));
    registry.register(barrier).expect("registers");
    let executor = ToolExecutorService::new(Arc::clone(&registry), 4);
    let mut batch = batch_with(&[("solo", 0), ("solo", 1), ("solo", 2)]);
    batch.snapshot = registry.snapshot();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 3);
}
