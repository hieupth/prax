//! The `task` tool at the executor level: two delegations in ONE batch
//! must run at the same time, and the delegator's per-child arguments
//! (`model`, `allowed_tools`) must reach the child turn's limits.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use prax_contract::llm::ContentBlock;
use prax_contract::orchestration::{ChildTurnLimits, ChildTurnReport, ChildTurnRunner};
use prax_contract::session::{AgentId, SessionId, SessionStore, StepId, TurnId};
use prax_contract::tool::{
    CancellationToken, NamespacedName, ToolBatch, ToolCall, ToolCallId, ToolContext, ToolImpl,
    ToolOutcome,
};
use prax_orchestration::manager::{Budget, SubagentManagerService};
use prax_orchestration::subagents::ChildExecutor;
use prax_orchestration::task_tool::TaskTool;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A child executor that holds every child at a rendezvous until
/// `required` children are in flight at once, recording the maximum
/// observed in-flight count (the engine tests' probe, applied at the
/// tool level). Phase 1 waits for the required count, phase 2 holds
/// every child there until ALL have observed it, so an early exit can
/// never hide the overlap. A one-at-a-time executor fails cleanly at
/// the deadline instead of deadlocking.
struct OverlapProbe {
    required: usize,
    in_flight: AtomicUsize,
    observed: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl OverlapProbe {
    fn new(required: usize) -> Self {
        Self {
            required,
            in_flight: AtomicUsize::new(0),
            observed: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        }
    }
}

impl ChildExecutor for OverlapProbe {
    fn run(
        &self,
        job: prax_orchestration::manager::ActivationJob,
    ) -> prax_orchestration::manager::ChildOutcome {
        let deadline = Instant::now() + Duration::from_secs(5);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        // Phase 1: wait for the required in-flight count.
        while self.in_flight.load(Ordering::SeqCst) < self.required {
            if Instant::now() >= deadline {
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                return prax_orchestration::manager::ChildOutcome {
                    activation: job.activation,
                    stop: prax_contract::orchestration::SubagentStop::Error,
                    output: "rendezvous timed out: the children never overlapped".to_owned(),
                };
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Phase 2: hold until every child has seen the overlap too.
        self.observed.fetch_add(1, Ordering::SeqCst);
        while self.observed.load(Ordering::SeqCst) < self.required && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        prax_orchestration::manager::ChildOutcome {
            activation: job.activation,
            stop: prax_contract::orchestration::SubagentStop::Completed,
            output: "overlapped".to_owned(),
        }
    }
}

fn task_call(call_id: &str, prompt: &str) -> ToolCall {
    ToolCall {
        call_id: ToolCallId(call_id.to_owned()),
        name: NamespacedName {
            namespace: "tool-subagent".to_owned(),
            name: "task".to_owned(),
        },
        arguments: serde_json::json!({ "prompt": prompt }),
    }
}

/// Two `task` calls in ONE batch must run their children AT THE SAME
/// TIME: real Claude Code runs subagents concurrently, so the tool must
/// not gate the batch one-at-a-time. Red on the old code: the tool
/// declared `Scheduling::Exclusive`, so the executor ran the batch as a
/// barrier and the first child waited alone at the rendezvous until its
/// deadline.
#[test]
fn two_task_calls_in_one_batch_overlap() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let probe = Arc::new(OverlapProbe::new(2));
    let executor: Arc<dyn ChildExecutor> = Arc::<OverlapProbe>::clone(&probe);
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let task = TaskTool::new(
        manager,
        executor,
        0,
        Budget {
            max_steps: 4,
            max_concurrent: 4,
        },
    );
    let registry = ToolRegistryService::new();
    let task_impl: Arc<dyn prax_tools::registry::ToolImpl> = Arc::new(task);
    registry.register(task_impl).expect("task registers");
    let executor_service = ToolExecutorService::new(Arc::new(registry), 2);

    let batch = ToolBatch {
        agent: AgentId(uuid::Uuid::new_v4()),
        session: SessionId(session.0),
        step: (TurnId(1), StepId(1)),
        snapshot: executor_service.snapshot_for_tests(),
        calls: vec![
            task_call("left", "left task"),
            task_call("right", "right task"),
        ],
        cancellation: CancellationToken::new(),
    };

    let settled = executor_service.execute(&batch, now_millis());

    assert_eq!(settled.len(), 2, "every call settled");
    for settled_call in &settled {
        let outcome = &settled_call.outcome;
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "both children met the two-way rendezvous: {outcome:?}"
        );
        if let ToolOutcome::Succeeded { content, .. } = outcome {
            let text = content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            });
            assert_eq!(
                text,
                Some("overlapped"),
                "the child ran to its terminal, not a timeout: {content:?}"
            );
        }
    }
    assert_eq!(
        probe.max_in_flight.load(Ordering::SeqCst),
        2,
        "two children were in flight simultaneously"
    );
}

/// A runner that captures the limits the child turn is driven under —
/// the witness that the delegator's per-child arguments reach the seam.
struct LimitsRecorder {
    seen: Arc<std::sync::Mutex<Option<ChildTurnLimits>>>,
}

impl ChildTurnRunner for LimitsRecorder {
    fn run_child_turn(
        &self,
        _agent: AgentId,
        _session: &SessionId,
        _task: &str,
        limits: ChildTurnLimits,
    ) -> Result<ChildTurnReport, String> {
        *self.seen.lock().expect("capture lock poisoned") = Some(limits);
        Ok(ChildTurnReport {
            final_text: "done".to_owned(),
            hit_step_limit: false,
        })
    }
}

/// One delegation through the REAL in-process executor, observed at the
/// runner seam: `TaskTool → manager → executor → ChildTurnLimits`.
fn delegate_with(arguments: &serde_json::Value) -> (Option<ToolOutcome>, Option<ChildTurnLimits>) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let seen = Arc::new(std::sync::Mutex::new(None));
    let child_executor = prax_orchestration::in_process::InProcessExecutor::new(
        Arc::clone(&sessions),
        Arc::new(LimitsRecorder {
            seen: Arc::clone(&seen),
        }),
    );
    let executor: Arc<dyn ChildExecutor> = Arc::new(child_executor);
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let task = TaskTool::new(
        manager,
        executor,
        0,
        Budget {
            max_steps: 4,
            max_concurrent: 2,
        },
    );
    let ctx = ToolContext {
        session: SessionId(session.0),
        agent: AgentId(uuid::Uuid::new_v4()),
        cancellation: CancellationToken::new(),
    };
    let outcome = task.invoke_with_session(&ctx, arguments);
    let captured = seen.lock().expect("capture lock poisoned").clone();
    (outcome, captured)
}

/// The delegator's per-child arguments travel the whole seam: `model`
/// lands as the child turn's route override, `allowed_tools` as its
/// tool restriction, and absent arguments restrict nothing (the
/// delegate's own step budget stays the limits' step count). Red on the
/// old code: neither field existed on the limits or the request.
#[test]
fn the_delegators_model_and_allowed_tools_reach_the_child_turn() {
    let route = serde_json::json!({ "provider": "scripted", "model": "cheap" });
    let (outcome, captured) = delegate_with(&serde_json::json!({
        "prompt": "write it up",
        "model": route,
        "allowed_tools": ["builtin/read", "builtin/grep"],
    }));
    assert!(
        matches!(outcome, Some(ToolOutcome::Succeeded { .. })),
        "the delegation completed: {outcome:?}"
    );
    assert_eq!(
        captured,
        Some(ChildTurnLimits {
            max_steps: 4,
            route: Some(prax_contract::llm::ModelRoute {
                provider: "scripted".to_owned(),
                model: "cheap".to_owned(),
            }),
            allowed_tools: Some(vec!["builtin/read".to_owned(), "builtin/grep".to_owned()]),
        }),
        "the per-child arguments reached the child turn's limits"
    );

    // Absent arguments restrict nothing — the default child.
    let (_outcome, captured) = delegate_with(&serde_json::json!({ "prompt": "plain" }));
    assert_eq!(
        captured,
        Some(ChildTurnLimits {
            max_steps: 4,
            route: None,
            allowed_tools: None,
        }),
        "no arguments means no override and no restriction"
    );
}

/// A malformed per-child argument is refused honestly at the argument
/// boundary — never silently ignored (silence would run the child on a
/// configuration the delegator believes it requested).
#[test]
fn a_malformed_model_argument_is_refused_honestly() {
    let (outcome, captured) = delegate_with(&serde_json::json!({
        "prompt": "write it up",
        "model": "cheap",
    }));
    let Some(ToolOutcome::Failed { error, content }) = outcome else {
        panic!("a string `model` must refuse: {outcome:?}");
    };
    assert!(
        matches!(error, prax_contract::error::Error::InvalidInput { .. }),
        "the refusal is an argument error: {error:?}"
    );
    let text = content.iter().find_map(|block| match block {
        ContentBlock::Text { text } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(
        text.map(str::to_owned),
        Some("`model` must be a {provider, model} route object".to_owned()),
        "the refusal names the expected shape: {content:?}"
    );
    assert!(
        captured.is_none(),
        "a refused delegation never runs a child: {captured:?}"
    );
}
