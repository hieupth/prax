//! Executor hooks: `pre_tool` refuses before dispatch, `post_tool`
//! observes after settlement without altering it, and the command
//! templates expand their placeholders with the quoting discipline —
//! a hostile value in the arguments must stay INERT.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use prax_contract::error::Error;
use prax_contract::session::SessionId;
use prax_contract::tool::{NamespacedName, ToolBatch, ToolCallId, ToolOutcome, ToolRegistry};
use prax_tools::Hooks;
use prax_tools::executor::ToolExecutorService;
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
        ok("ran")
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

/// One batch with a single `count` call carrying `arguments`.
fn counting_batch(registry: &Arc<dyn ToolRegistry>, arguments: serde_json::Value) -> ToolBatch {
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
            arguments,
        }],
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

fn failure_message(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failed { error, .. } => error.to_string(),
        other => panic!("expected failure, got {other:?}"),
    }
}

fn content_text(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failed { content, .. } | ToolOutcome::Succeeded { content, .. } => {
            match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("no text block, got {other:?}"),
            }
        }
        other => panic!("expected a settled outcome with text, got {other:?}"),
    }
}

/// RED (pc4-hooks): hooks did not exist at all. A non-zero `pre_tool`
/// exit REFUSES the call with the hook's output as the reason
/// (`SecurityDenied` semantics), and the tool never runs.
#[test]
fn pre_hook_refusal_blocks_the_tool_with_the_reason() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let registered: Arc<Counting> = Arc::clone(&counter);
    let registered: Arc<dyn ToolImpl> = registered;
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2).with_hooks(Hooks {
        pre_tool: vec!["echo operator-veto; exit 3".to_owned()],
        post_tool: Vec::new(),
    });
    let batch = counting_batch(&registry, serde_json::json!({}));
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(
        settled.len(),
        1,
        "the refusal settles IN the batch — the model must see it"
    );
    let ToolOutcome::Failed { error, .. } = &settled[0].outcome else {
        panic!(
            "a refused call must settle Failed, got {:?}",
            settled[0].outcome
        );
    };
    assert!(
        matches!(error, Error::SecurityDenied { .. }),
        "the refusal is a security denial: {error:?}"
    );
    assert!(
        content_text(&settled[0].outcome).contains("operator-veto"),
        "the hook's own output is the reason: {:?}",
        settled[0].outcome
    );
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "the pre-hook refusal blocks the dispatch — the tool never ran"
    );
}

/// RED (pc4-hooks): a failing `post_tool` hook is logged, never
/// alters the settlement — the call's outcome is the tool's own.
#[test]
fn post_hook_failure_does_not_change_the_settlement() {
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let registered: Arc<Counting> = Arc::clone(&counter);
    let registered: Arc<dyn ToolImpl> = registered;
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2).with_hooks(Hooks {
        pre_tool: Vec::new(),
        post_tool: vec!["exit 4".to_owned()],
    });
    let batch = counting_batch(&registry, serde_json::json!({}));
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert_eq!(settled.len(), 1);
    assert!(
        matches!(settled[0].outcome, ToolOutcome::Succeeded { .. }),
        "a failing post-hook must not fail the settled call: {:?}",
        settled[0].outcome
    );
    assert_eq!(content_text(&settled[0].outcome), "ran");
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        1,
        "the tool ran normally; the post-hook only observes"
    );
}

/// RED (pc4-hooks): placeholders expand, and the quoting discipline
/// keeps the values INERT — a single quote inside the tool arguments
/// reaches the hook byte-for-byte, never executed as shell.
#[test]
fn hook_placeholders_expand_and_quoting_stays_inert() {
    let args = serde_json::json!({ "path": "it's here" });
    let tag = format!(
        "prax-hook-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let args_probe = std::env::temp_dir().join(format!("{tag}-args"));
    let ids_probe = std::env::temp_dir().join(format!("{tag}-ids"));
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let registered: Arc<Counting> = Arc::clone(&counter);
    let registered: Arc<dyn ToolImpl> = registered;
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2).with_hooks(Hooks {
        pre_tool: Vec::new(),
        post_tool: vec![
            // {args_json} is the arguments JSON, single-quote-safe: the
            // embedded `'` must arrive as data, not close the quoting.
            format!("printf '%s' {{args_json}} > '{}'", args_probe.display()),
            format!(
                "printf '%s' 'tool={{tool}} session={{session}}' > '{}'",
                ids_probe.display()
            ),
        ],
    });
    let batch = counting_batch(&registry, args.clone());
    let session = batch.session.0.to_string();
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert!(
        matches!(settled[0].outcome, ToolOutcome::Succeeded { .. }),
        "the echoing hooks succeed: {:?}",
        settled[0].outcome
    );
    let got = std::fs::read_to_string(&args_probe).expect("the args hook wrote its probe");
    assert_eq!(
        got,
        args.to_string(),
        "the arguments JSON reached the hook byte-for-byte — quoting inert"
    );
    let ids = std::fs::read_to_string(&ids_probe).expect("the ids hook wrote its probe");
    assert_eq!(
        ids,
        format!("tool=t/count session={session}"),
        "{{tool}} and {{session}} expand to the dispatch's own facts: {ids:?}"
    );
    let _ = std::fs::remove_file(&args_probe);
    let _ = std::fs::remove_file(&ids_probe);
}

/// RED (pc4-hooks): a hook has a hard budget — a hung `pre_tool` is
/// killed at it, and the kill counts as a refusal (fail closed), not
/// a hang.
#[test]
fn a_hung_pre_hook_is_killed_at_the_budget_and_refuses() {
    let started = std::time::Instant::now();
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let registered: Arc<Counting> = Arc::clone(&counter);
    let registered: Arc<dyn ToolImpl> = registered;
    registry.register(registered).expect("registers");
    let executor = ToolExecutorService::ungated(Arc::clone(&registry), 2).with_hooks(Hooks {
        pre_tool: vec!["sleep 30".to_owned()],
        post_tool: Vec::new(),
    });
    let batch = counting_batch(&registry, serde_json::json!({}));
    let settled = executor.execute(&batch, prax_contract::session::Timestamp(0));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the executor must not hang on a hung hook; took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            &settled[0].outcome,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "a timed-out pre-hook refuses closed: {:?}",
        settled[0].outcome
    );
    assert!(
        failure_message(&settled[0].outcome).contains("timed out"),
        "the refusal names the budget kill: {:?}",
        settled[0].outcome
    );
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        0,
        "the killed hook never let the tool dispatch"
    );
}
