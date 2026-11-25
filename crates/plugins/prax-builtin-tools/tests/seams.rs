//! The contract seams, end to end with fakes: each of the four seams
//! the built-in tools consume is satisfied by a test double, and the
//! tools accept it — through the publication slots the plugin resolves
//! in its apply, and through the public constructors. No provider
//! plugin anywhere in this file. The consumer-side mirror of the
//! contract crate's own seam tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordis_core::Plugin;
use prax_builtin_tools::{Always, BuiltinToolsPlugin, RunTool, WorkspaceRoot, WriteTool};
use prax_contract::approval::{
    ApprovalId, ApprovalLedger, ApprovalLedgerSlot, ApprovalRequest, Decision as ApprovalDecision,
    DecisionOutcome, PendingApproval, Recheck,
};
use prax_contract::auth::PrincipalId;
use prax_contract::background::{
    BackgroundRegistry, BackgroundRegistrySlot, BackgroundSpawnFailure, BackgroundTaskSnapshot,
    BackgroundTaskStatus,
};
use prax_contract::error::{EffectStatus, Error, PolicyRef};
use prax_contract::ledger::{EffectLedger, EffectLedgerSlot, EffectPermit};
use prax_contract::sandbox::{
    EnforcementReport, SandboxError, SandboxMode, SandboxPreflight, SandboxPreflightSlot,
};
use prax_contract::session::{AgentId, FileSnapshot, OperationId, SessionId, Timestamp};
use prax_contract::terminal::{
    TerminalExecutor, TerminalExecutorService, TerminalFailure, TerminalOutput,
};
use prax_contract::tool::{
    Decision as PolicyDecision, NamespacedName, SealedDecision, ToolContext, ToolImpl, ToolOutcome,
    ToolRegistrySlot, VerdictPolicy, VerdictPolicySlot,
};
use prax_tools::registry::ToolRegistryService;

// ---------- fakes: one per seam ----------

/// An effect ledger that accepts every step and records the whole
/// transaction, so the tests read what the tool settled.
#[derive(Debug, Default)]
struct RecordingLedger {
    steps: Mutex<Vec<&'static str>>,
    settled: Mutex<Vec<EffectStatus>>,
}

impl RecordingLedger {
    fn steps(&self) -> Vec<&'static str> {
        self.steps.lock().expect("ledger steps lock").clone()
    }

    fn settlements(&self) -> Vec<EffectStatus> {
        self.settled.lock().expect("ledger settled lock").clone()
    }
}

impl EffectLedger for RecordingLedger {
    fn begin_effect(
        &self,
        session: &SessionId,
        _input_hash: &str,
        _actor: PrincipalId,
        _policy: PolicyRef,
        _parent: (AgentId, SessionId),
        _before: Option<&FileSnapshot>,
        _now: Timestamp,
    ) -> Result<EffectPermit, String> {
        self.steps.lock().expect("ledger steps lock").push("begin");
        Ok(EffectPermit {
            operation: OperationId(session.0),
            session: session.clone(),
        })
    }

    fn mark_dispatched(&self, _permit: &EffectPermit, _now: Timestamp) -> Result<(), String> {
        self.steps.lock().expect("ledger steps lock").push("mark");
        Ok(())
    }

    fn settle(
        &self,
        _permit: &EffectPermit,
        status: EffectStatus,
        _now: Timestamp,
    ) -> Result<(), String> {
        self.steps.lock().expect("ledger steps lock").push("settle");
        self.settled
            .lock()
            .expect("ledger settled lock")
            .push(status);
        Ok(())
    }
}

/// A verdict policy that allows everything, for as long as `current`
/// says its sealed decisions are still current.
struct FlippingPolicy {
    current: Mutex<bool>,
}

impl FlippingPolicy {
    fn allowing() -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(true),
        })
    }

    fn flip(&self) {
        *self.current.lock().expect("policy lock") = false;
    }
}

impl VerdictPolicy for FlippingPolicy {
    fn decide(&self, _tool: &NamespacedName) -> PolicyDecision {
        PolicyDecision::Allow
    }

    fn seal(&self, decision: PolicyDecision) -> SealedDecision {
        SealedDecision {
            decision,
            policy_revision: 1,
            rule_count: 0,
        }
    }

    fn still_current(&self, _sealed: &SealedDecision) -> bool {
        *self.current.lock().expect("policy lock")
    }
}

/// A verdict policy that wants every call asked — the `ask` path of the
/// guard chain, which the approval-ledger seam exists for.
struct AskingPolicy;

impl VerdictPolicy for AskingPolicy {
    fn decide(&self, tool: &NamespacedName) -> PolicyDecision {
        PolicyDecision::Ask {
            reason: format!("`{tool}` requires approval"),
        }
    }

    fn seal(&self, decision: PolicyDecision) -> SealedDecision {
        SealedDecision {
            decision,
            policy_revision: 1,
            rule_count: 0,
        }
    }

    fn still_current(&self, _sealed: &SealedDecision) -> bool {
        true
    }
}

/// An approval ledger that records every ask and answers the dispatch
/// recheck with `verdict`.
struct ScriptedApproval {
    verdict: Recheck,
    steps: Mutex<Vec<String>>,
}

impl ScriptedApproval {
    fn answering(verdict: Recheck) -> Arc<Self> {
        Arc::new(Self {
            verdict,
            steps: Mutex::new(Vec::new()),
        })
    }

    fn steps(&self) -> Vec<String> {
        self.steps.lock().expect("approval steps lock").clone()
    }
}

impl ApprovalLedger for ScriptedApproval {
    fn request(
        &self,
        _session: &SessionId,
        request: ApprovalRequest,
        now: Timestamp,
    ) -> Result<PendingApproval, String> {
        self.steps
            .lock()
            .expect("approval steps lock")
            .push(format!("request {}", request.operation_hash));
        Ok(PendingApproval {
            approval: ApprovalId(uuid::Uuid::new_v4()),
            operation_hash: request.operation_hash,
            expires_at: Timestamp(now.0 + request.expires_after_ms),
        })
    }

    fn decide(
        &self,
        _session: &SessionId,
        _approval: &ApprovalId,
        decision: ApprovalDecision,
        _now: Timestamp,
    ) -> Result<DecisionOutcome, String> {
        self.steps
            .lock()
            .expect("approval steps lock")
            .push(format!("decide {decision:?}"));
        Ok(DecisionOutcome::Decided {
            outcome: prax_contract::session::ApprovalOutcome::AllowedOnce,
        })
    }

    fn recheck(
        &self,
        _session: &SessionId,
        _approval: &ApprovalId,
        operation_hash: &str,
        _now: Timestamp,
    ) -> Recheck {
        self.steps
            .lock()
            .expect("approval steps lock")
            .push(format!("recheck {operation_hash}"));
        self.verdict
    }
}

/// A sandbox that answers every command with an unconfined report and
/// records what it was asked.
struct ReportingSandbox {
    asked: Mutex<Vec<String>>,
}

impl SandboxPreflight for ReportingSandbox {
    fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        self.asked
            .lock()
            .expect("sandbox lock")
            .push(command.to_owned());
        Ok(EnforcementReport {
            enforced: false,
            details: "fake: unconfined".to_owned(),
            evidence: serde_json::json!({ "mode": "unconfined", "command": command }),
        })
    }
}

/// A sandbox that cannot answer for any execution: fails closed.
struct RefusingSandbox;

impl SandboxPreflight for RefusingSandbox {
    fn preflight_command(&self, _command: &str) -> Result<EnforcementReport, SandboxError> {
        Err(SandboxError::NotEnforceable {
            mode: SandboxMode::Unconfined,
        })
    }
}

/// A terminal seam that records every command and exits 0.
struct RecordingExecutor(Mutex<Vec<String>>);

impl TerminalExecutor for RecordingExecutor {
    fn run(
        &self,
        _agent: &AgentId,
        command: &str,
        _timeout: Duration,
    ) -> Result<TerminalOutput, TerminalFailure> {
        self.0
            .lock()
            .expect("executor lock")
            .push(command.to_owned());
        Ok(TerminalOutput {
            output: String::new(),
            exit_code: Some(0),
            timed_out: false,
            truncated: false,
            cancelled: false,
        })
    }
}

/// A background registry with the real SHAPE but no processes: it
/// backgrounds any command as a running task, so the plugin-wiring
/// test exercises the whole `run_in_background` path without spawning
/// shells.
#[derive(Debug, Default)]
struct RecordingBackground;

impl BackgroundRegistry for RecordingBackground {
    fn spawn(&self, _agent: &AgentId, _command: &str) -> Result<String, BackgroundSpawnFailure> {
        Ok("bg-5".to_owned())
    }

    fn snapshot(&self, _agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
        Some(BackgroundTaskSnapshot {
            task_id: task_id.to_owned(),
            status: BackgroundTaskStatus::Running,
            output: String::new(),
        })
    }

    fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
        self.snapshot(agent, task_id)
    }
}

fn executor() -> Arc<RecordingExecutor> {
    Arc::new(RecordingExecutor(Mutex::new(Vec::new())))
}

fn commands(executor: &RecordingExecutor) -> Vec<String> {
    executor.0.lock().expect("executor lock").clone()
}

fn tool_ctx() -> ToolContext {
    let id = uuid::Uuid::new_v4();
    ToolContext {
        session: SessionId(id),
        agent: AgentId(id),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

fn workspace(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("prax-seams-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn text_of(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failed { content, .. } | ToolOutcome::Succeeded { content, .. } => {
            match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("no text block, got {other:?}"),
            }
        }
        other => panic!("expected a settled content outcome, got {other:?}"),
    }
}

/// A `run` tool over the four fakes, through the public constructor.
fn run_over<P>(
    executor: Arc<RecordingExecutor>,
    policy: Arc<P>,
    approval: Arc<ScriptedApproval>,
    ledger: Arc<RecordingLedger>,
) -> RunTool
where
    P: VerdictPolicy + 'static,
{
    RunTool::new(executor, policy, approval, ledger)
}

// ---------- the plugin resolves every slot and wires the fakes into the tools ----------

/// A stack mounted through the plugin's real apply over five fakes —
/// one per slot — with no provider plugin in sight.
struct Mounted {
    registry: Arc<ToolRegistryService>,
    ledger: Arc<RecordingLedger>,
    sandbox: Arc<ReportingSandbox>,
    executor: Arc<RecordingExecutor>,
}

async fn mount_over_fakes(root: std::path::PathBuf) -> Mounted {
    mount_over_fakes_with(root, None).await
}

/// The same stack with an OPTIONAL `prax/background-registry` slot: the
/// background seam is mounted only where an engine publishes it, and
/// the tests below pin what the tool surface looks like in both cases.
async fn mount_over_fakes_with(
    root: std::path::PathBuf,
    background: Option<Arc<dyn BackgroundRegistry>>,
) -> Mounted {
    let ledger = Arc::new(RecordingLedger::default());
    let policy = FlippingPolicy::allowing();
    let approval = ScriptedApproval::answering(Recheck::Allow);
    let sandbox = Arc::new(ReportingSandbox {
        asked: Mutex::new(Vec::new()),
    });
    let executor = executor();
    let registry = Arc::new(ToolRegistryService::new());

    // The publication slots, each carrying a fake — what the provider
    // plugins would publish. Move-and-coerce for every seam, exactly
    // like the provider plugins do.
    let ctx = cordis_core::Context::new();
    let registry_seam = Arc::clone(&registry);
    let registry_seam: Arc<dyn prax_contract::tool::ToolRegistry> = registry_seam;
    let _seat_registry = ctx
        .provide(Arc::new(ToolRegistrySlot {
            registry: registry_seam,
        }))
        .expect("provide registry");
    let executor_seam = Arc::clone(&executor);
    let executor_seam: Arc<dyn TerminalExecutor> = executor_seam;
    let _seat_executor = ctx
        .provide(Arc::new(TerminalExecutorService {
            executor: executor_seam,
        }))
        .expect("provide executor");
    let policy_seam = Arc::clone(&policy);
    let policy_seam: Arc<dyn VerdictPolicy> = policy_seam;
    let _seat_policy = ctx
        .provide(Arc::new(VerdictPolicySlot {
            policy: policy_seam,
        }))
        .expect("provide verdict policy");
    let approval_seam = Arc::clone(&approval);
    let approval_seam: Arc<dyn ApprovalLedger> = approval_seam;
    let _seat_approval = ctx
        .provide(Arc::new(ApprovalLedgerSlot {
            ledger: approval_seam,
        }))
        .expect("provide approval ledger");
    let ledger_seam = Arc::clone(&ledger);
    let ledger_seam: Arc<dyn EffectLedger> = ledger_seam;
    let _seat_ledger = ctx
        .provide(Arc::new(EffectLedgerSlot {
            ledger: ledger_seam,
        }))
        .expect("provide effect ledger");
    let sandbox_seam = Arc::clone(&sandbox);
    let sandbox_seam: Arc<dyn SandboxPreflight> = sandbox_seam;
    let _seat_sandbox = ctx
        .provide(Arc::new(SandboxPreflightSlot {
            preflight: sandbox_seam,
        }))
        .expect("provide sandbox");
    // The session store the todo/rewind tools persist through — the
    // concrete in-memory store is a fixture, mounted under the contract
    // slot exactly like the provider plugin would.
    let store_seam: Arc<dyn prax_contract::session::SessionStore> = Arc::new(
        prax_sessions::core::SessionCore::new(Arc::new(prax_sessions::core::InMemorySink::new())),
    );
    let _seat_store = ctx
        .provide(Arc::new(prax_contract::session::SessionStoreSlot {
            store: store_seam,
        }))
        .expect("provide session store");

    let _seat_background = background.map(|registry| {
        ctx.provide(Arc::new(BackgroundRegistrySlot { registry }))
            .expect("provide background registry")
    });

    let plugin = BuiltinToolsPlugin::new(root);
    let input = plugin.prepare(()).expect("infallible prepare");
    plugin.apply(ctx, &input).await.expect("the tools mount");
    Mounted {
        registry,
        ledger,
        sandbox,
        executor,
    }
}

impl Mounted {
    fn tool(&self, name: &str) -> Arc<dyn ToolImpl> {
        let snapshot = self.registry.snapshot();
        self.registry
            .resolve(&snapshot, name)
            .expect("the tool is registered")
            .implementation
    }
}

#[tokio::test]
async fn the_plugin_wires_fakes_from_every_slot_into_run() {
    let mounted = mount_over_fakes(workspace("apply-run")).await;
    // `run` preflights through the sandbox slot, executes through the
    // executor slot, and settles through the effect-ledger slot — the
    // sandbox's evidence lands in the receipt the fake ledger recorded.
    let outcome = mounted
        .tool("builtin/run")
        .invoke_with_session(&tool_ctx(), &serde_json::json!({ "command": "echo hi" }))
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        *mounted.sandbox.asked.lock().expect("sandbox lock"),
        vec!["echo hi".to_owned()],
        "the command answered the sandbox through the slot"
    );
    assert_eq!(commands(&mounted.executor), vec!["echo hi".to_owned()]);
    assert_eq!(mounted.ledger.steps(), vec!["begin", "mark", "settle"]);
    let settled = mounted.ledger.settlements();
    let receipt = match settled.as_slice() {
        [EffectStatus::Succeeded { receipt }] => receipt,
        other => panic!("one succeeded settlement: {other:?}"),
    };
    assert_eq!(
        receipt.kind, "sandbox",
        "the receipt names the enforcement: {receipt:?}"
    );
    assert_eq!(receipt.evidence["enforced"], serde_json::Value::Bool(false));
    assert_eq!(receipt.evidence["evidence"]["command"], "echo hi");
    assert_eq!(
        receipt.evidence["exit_code"],
        serde_json::Value::Number(0.into())
    );
}

#[tokio::test]
async fn the_plugin_wires_fakes_from_every_slot_into_write() {
    let root = workspace("apply-write");
    let mounted = mount_over_fakes(root.clone()).await;
    // `write` settles through the same effect-ledger slot.
    let outcome = mounted
        .tool("builtin/write")
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "path": "a.txt", "content": "x" }),
        )
        .expect("write handles session-aware calls");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).expect("written"),
        "x"
    );
    assert_eq!(mounted.ledger.steps(), vec!["begin", "mark", "settle"]);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------- the effect-ledger seam drives a write ----------

#[test]
fn an_effect_ledger_fake_drives_a_write() {
    let root = workspace("write");
    let ledger = Arc::new(RecordingLedger::default());
    let write = WriteTool::new(
        WorkspaceRoot::new(root.clone()),
        FlippingPolicy::allowing(),
        ScriptedApproval::answering(Recheck::Allow),
        Arc::clone(&ledger),
    );

    let outcome = write
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "path": "a.txt", "content": "hello" }),
        )
        .expect("write handles session-aware calls");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).expect("written"),
        "hello"
    );
    assert_eq!(
        ledger.steps(),
        vec!["begin", "mark", "settle"],
        "intent, dispatch marker, one settlement"
    );
    let settled = ledger.settlements();
    let receipt = match settled.as_slice() {
        [EffectStatus::Succeeded { receipt }] => receipt,
        other => panic!("one settlement: {other:?}"),
    };
    assert_eq!(receipt.kind, "write");
    assert_eq!(receipt.evidence, serde_json::json!({ "bytes": 5 }));
    let _ = std::fs::remove_dir_all(&root);
}

// ---------- the verdict-policy seam: a flipping seal refuses at dispatch ----------

#[test]
fn a_verdict_policy_fake_whose_seal_flips_refuses_the_dispatch() {
    let policy = FlippingPolicy::allowing();
    let ledger = Arc::new(RecordingLedger::default());
    let executor = executor();
    let run = run_over(
        Arc::clone(&executor),
        Arc::clone(&policy),
        ScriptedApproval::answering(Recheck::Allow),
        Arc::clone(&ledger),
    );
    // The control: an unflipped seal dispatches.
    let outcome = run
        .invoke_with_session(&tool_ctx(), &serde_json::json!({ "command": "echo first" }))
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "{outcome:?}"
    );
    assert_eq!(commands(&executor), vec!["echo first".to_owned()]);
    assert_eq!(ledger.steps(), vec!["begin", "mark", "settle"]);

    // The policy swaps between the check and the dispatch: the seal is
    // no longer current, so nothing runs and nothing is ledgered.
    policy.flip();
    let outcome = run
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "command": "echo second" }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::Failed {
            error: Error::SecurityDenied { policy: reason },
            ..
        } => assert!(
            reason.0.contains("policy changed mid-flight"),
            "names the swap: {}",
            reason.0
        ),
        other => panic!("expected the revalidation refusal, got {other:?}"),
    }
    assert_eq!(
        commands(&executor),
        vec!["echo first".to_owned()],
        "the refused call never reached the shell"
    );
    assert_eq!(
        ledger.steps(),
        vec!["begin", "mark", "settle"],
        "the refused call opened no transaction"
    );
}

// ---------- the approval-ledger seam carries an ask to dispatch ----------

#[test]
fn an_approval_ledger_fake_carries_an_ask_verdict_to_dispatch() {
    let approval = ScriptedApproval::answering(Recheck::Allow);
    let ledger = Arc::new(RecordingLedger::default());
    let executor = executor();
    let run = run_over(
        Arc::clone(&executor),
        Arc::new(AskingPolicy),
        Arc::clone(&approval),
        Arc::clone(&ledger),
    );
    run.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let outcome = run
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "command": "cargo build" }),
        )
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "{outcome:?}"
    );
    assert_eq!(commands(&executor), vec!["cargo build".to_owned()]);
    // request → decide → recheck, in order, against the exact digest the
    // tool computed for the command (FNV-1a of "cargo build").
    let digest = fnv1a64_hex("cargo build");
    assert_eq!(
        approval.steps(),
        vec![
            format!("request {digest}"),
            "decide AllowOnce".to_owned(),
            format!("recheck {digest}"),
        ],
        "the ask rode the ledger seam end to end"
    );
    assert_eq!(ledger.steps(), vec!["begin", "mark", "settle"]);
}

#[test]
fn an_approval_ledger_fake_that_no_longer_allows_refuses_the_dispatch() {
    let ledger = Arc::new(RecordingLedger::default());
    let executor = executor();
    let run = run_over(
        Arc::clone(&executor),
        Arc::new(AskingPolicy),
        ScriptedApproval::answering(Recheck::Deny),
        Arc::clone(&ledger),
    );
    run.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let outcome = run
        .invoke_with_session(&tool_ctx(), &serde_json::json!({ "command": "rm -rf /" }))
        .expect("run handles sessions");
    let text = text_of(&outcome);
    assert!(
        text.contains("no longer permits this command at dispatch (Deny)"),
        "the ledger's verdict, not the decider's answer, decides: {text}"
    );
    assert!(commands(&executor).is_empty(), "nothing spawned");
    assert!(ledger.steps().is_empty(), "no transaction opened");
}

// ---------- the background-registry seam: the task surface mounts only where tasks can ----------

/// RED (pc6): with the seam mounted, `run_in_background` backgrounds
/// through it and `builtin/task_output` is REGISTERED — the two verbs
/// of the task door appear together or not at all.
#[tokio::test]
async fn the_background_slot_mounts_run_in_background_and_task_output() {
    let mounted = mount_over_fakes_with(
        workspace("apply-background"),
        Some(Arc::new(RecordingBackground)),
    )
    .await;
    // task_output is advertised exactly when the registry is.
    let snapshot = mounted.registry.snapshot();
    assert!(
        mounted
            .registry
            .resolve(&snapshot, "builtin/task_output")
            .is_ok(),
        "task_output is registered beside the mounted seam"
    );
    let outcome = mounted
        .tool("builtin/run")
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "command": "cargo watch", "run_in_background": true }),
        )
        .expect("run handles sessions");
    let ToolOutcome::Succeeded { value, content, .. } = &outcome else {
        panic!("the backgrounded run succeeds: {outcome:?}");
    };
    assert_eq!(value["task_id"], "bg-5");
    let text = match content.first() {
        Some(prax_contract::llm::ContentBlock::Text { text }) => text,
        other => panic!("no text block, got {other:?}"),
    };
    assert!(
        text.contains("exit: backgrounded") && text.contains("task: bg-5"),
        "the task id is the headline fact: {text}"
    );
    // The foreground executor was never touched: the effect went
    // through the background seam.
    assert!(
        commands(&mounted.executor).is_empty(),
        "the backgrounded run must not reach the foreground executor"
    );
}

/// RED (pc6): with NO seam mounted, the tool surface stays exactly as
/// before — no `builtin/task_output` advertisement, and a backgrounded run
/// refuses before dispatch instead of silently running in the
/// foreground.
#[tokio::test]
async fn without_the_background_slot_there_is_no_task_surface() {
    let mounted = mount_over_fakes_with(workspace("apply-no-background"), None).await;
    let snapshot = mounted.registry.snapshot();
    assert!(
        mounted
            .registry
            .resolve(&snapshot, "builtin/task_output")
            .is_err(),
        "task_output is not advertised without the seam"
    );
    let outcome = mounted
        .tool("builtin/run")
        .invoke_with_session(
            &tool_ctx(),
            &serde_json::json!({ "command": "echo never", "run_in_background": true }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::Failed {
            error: Error::InvalidInput { .. },
            ..
        } => {}
        other => panic!("expected the honest unavailability refusal, got {other:?}"),
    }
    assert!(
        commands(&mounted.executor).is_empty(),
        "the refused call never reached the foreground shell"
    );
    assert_eq!(
        mounted.ledger.steps(),
        vec!["begin", "settle"],
        "refused before dispatch: no marker, one failure settlement"
    );
}

// ---------- the sandbox-preflight seam: a refusal settles failed and never spawns ----------
#[test]
fn a_refusing_sandbox_fake_settles_failed_and_never_spawns() {
    let ledger = Arc::new(RecordingLedger::default());
    let executor = executor();
    let run = run_over(
        Arc::clone(&executor),
        FlippingPolicy::allowing(),
        ScriptedApproval::answering(Recheck::Allow),
        Arc::clone(&ledger),
    );
    run.attach_sandbox(Arc::new(RefusingSandbox));
    let outcome = run
        .invoke_with_session(&tool_ctx(), &serde_json::json!({ "command": "rm -rf /" }))
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::Failed {
            error: Error::SecurityDenied { policy },
            content,
        } => {
            assert!(
                policy.0.contains("sandbox preflight refused"),
                "{}",
                policy.0
            );
            assert!(policy.0.contains("no silent downgrade"), "{}", policy.0);
            let text = match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("no text block, got {other:?}"),
            };
            assert!(text.contains("nothing was executed"), "{text}");
        }
        other => panic!("expected a SecurityDenied failure, got {other:?}"),
    }
    assert!(
        commands(&executor).is_empty(),
        "a refused command never spawns"
    );
    // intent → settled-failed with the sandbox's reason; never marked.
    assert_eq!(ledger.steps(), vec!["begin", "settle"]);
    assert!(matches!(
        &ledger.settlements()[..],
        [EffectStatus::Failed {
            error: Error::SecurityDenied { .. }
        }]
    ));
}

/// FNV-1a (64-bit), computed independently of the implementation.
fn fnv1a64_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}
