//! `run_in_background` and `builtin/task_output` end to end over the
//! REAL shell registry (prax-shell is a dev-dependency fixture, exactly
//! like the other concrete services): the immediate task id, the
//! streaming tail, the kill, the honest no-registry refusal, and the
//! unchanged foreground path.

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prax_builtin_tools::RunTool;
use prax_contract::auth::PrincipalId;
use prax_contract::background::BackgroundRegistry;
use prax_contract::error::{EffectStatus, Error, PolicyRef};
use prax_contract::ledger::{EffectLedger, EffectPermit};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{
    AgentId, FileSnapshot, OperationId, SessionId, SessionStore, Timestamp,
};
use prax_contract::tool::{ToolContext, ToolImpl, ToolOutcome};
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::core::{InMemorySink, SessionCore};
use prax_shell::background::BackgroundTaskRegistry;
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;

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

fn sessions() -> Arc<dyn SessionStore> {
    Arc::new(SessionCore::new(Arc::new(InMemorySink::new())))
}

/// A `run` tool over the real shell engine, with the real background
/// registry mounted beside it; the ledger is the recording fake.
fn real_run(
    ledger: &Arc<RecordingLedger>,
    registry: Option<Arc<dyn BackgroundRegistry>>,
) -> (RunTool, SessionId) {
    let sessions = sessions();
    let session = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session")
        .id();
    let engine = Arc::new(TerminalService::default());
    let tool = RunTool::new(
        Arc::new(ConcreteTerminalExecutor { engine }),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/run", Effect::Allow)],
                Effect::Deny,
            )),
        }),
        Arc::new(prax_approval::approval::ApprovalService::new(Arc::clone(
            &sessions,
        ))),
        Arc::clone(ledger),
    );
    if let Some(registry) = registry {
        tool.attach_background(registry);
    }
    (tool, session)
}

fn ctx_for(session: &SessionId) -> ToolContext {
    ToolContext {
        session: SessionId(session.0),
        agent: AgentId(session.0),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

fn text_of(outcome: &ToolOutcome) -> String {
    let content = match outcome {
        ToolOutcome::Failed { content, .. } | ToolOutcome::Succeeded { content, .. } => content,
        other => panic!("expected a settled content outcome, got {other:?}"),
    };
    match content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("no text block, got {other:?}"),
    }
}

/// The live-process count matching `pattern` (the bracket class keeps
/// pgrep from matching its own command line).
fn live_matches(pattern: &str) -> usize {
    let output = Command::new("pgrep")
        .arg("-c")
        .arg("-f")
        .arg(pattern)
        .output()
        .expect("pgrep runs");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

fn until(deadline: Duration, mut check: impl FnMut() -> bool, what: &str) {
    let started = Instant::now();
    while !check() {
        assert!(
            started.elapsed() < deadline,
            "never {what} within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The settled status behind one call, from the recording ledger.
fn one_settlement(ledger: &RecordingLedger) -> EffectStatus {
    let settled = ledger.settlements();
    assert_eq!(settled.len(), 1, "exactly one settlement: {settled:?}");
    settled.into_iter().next().expect("one settlement")
}

/// RED (pc6): `run_in_background` returns the task id IMMEDIATELY —
/// wall time under a second for a `sleep 5` — and the ledger settles
/// honestly: the spawn is OBSERVED (Succeeded, evidence kind
/// `background`, the task id recorded), never an `UnknownEffect`.
#[test]
fn run_in_background_returns_a_task_id_immediately() {
    let ledger = Arc::new(RecordingLedger::default());
    let (registry, _engine) = shell_registry();
    let (tool, session) = real_run(&ledger, Some(Arc::clone(&registry)));
    let started = Instant::now();
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({ "command": "sleep 5", "run_in_background": true }),
        )
        .expect("run handles sessions");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the backgrounded call must return immediately, took {:?}",
        started.elapsed()
    );
    let text = text_of(&outcome);
    assert!(
        text.contains("exit: backgrounded"),
        "the header names the backgrounding: {text}"
    );
    assert!(text.contains("task: bg-1"), "the task id is named: {text}");
    match one_settlement(ledger.as_ref()) {
        EffectStatus::Succeeded { receipt } => {
            assert_eq!(receipt.kind, "background", "evidence kind: {receipt:?}");
            assert_eq!(
                receipt.evidence["task_id"], "bg-1",
                "the task id rides in the receipt's evidence: {receipt:?}"
            );
        }
        other => panic!("the spawn settled Succeeded, got {other:?}"),
    }
    // Cleanup: the sleeper must not outlive the test.
    registry
        .kill(&AgentId(session.0), "bg-1")
        .expect("our own task kills");
}

/// RED (pc6): the Claude-Code-shaped loop — background a sleeper that
/// emits a marker, poll `task_output` until the marker appears, then
/// until the task completes with exit 0.
#[test]
fn task_output_streams_the_tail() {
    let ledger = Arc::new(RecordingLedger::default());
    let (registry, _engine) = shell_registry();
    let (run, session) = real_run(&ledger, Some(Arc::clone(&registry)));
    let output = prax_builtin_tools::TaskOutputTool::new(Arc::clone(&registry));
    let first = run
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({
                "command": "sleep 0.4; echo bgtail-MK7",
                "run_in_background": true,
            }),
        )
        .expect("run handles sessions");
    let task_id = task_id_of(&first);
    until(
        Duration::from_secs(10),
        || {
            text_of(
                &output
                    .invoke_with_session(
                        &ctx_for(&session),
                        &serde_json::json!({ "task_id": task_id }),
                    )
                    .expect("task_output handles sessions"),
            )
            .contains("bgtail-MK7")
        },
        "see the marker stream into the tail",
    );
    until(
        Duration::from_secs(10),
        || {
            let text = text_of(
                &output
                    .invoke_with_session(
                        &ctx_for(&session),
                        &serde_json::json!({ "task_id": task_id }),
                    )
                    .expect("task_output handles sessions"),
            );
            text.contains("status: completed (exit 0)")
        },
        "see the task complete with exit 0",
    );
}

/// RED (pc6): `kill: true` stops the task's WHOLE process group,
/// pgrep-verified under a unique marker, and the tool reports the task
/// killed.
#[test]
fn task_kill_stops_the_process() {
    let ledger = Arc::new(RecordingLedger::default());
    let (registry, _engine) = shell_registry();
    let (run, session) = real_run(&ledger, Some(Arc::clone(&registry)));
    let output = prax_builtin_tools::TaskOutputTool::new(Arc::clone(&registry));
    let marker = format!("tkill-{}", uuid::Uuid::new_v4().simple());
    let first = run
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({
                // The sleeps background BEFORE the trailing comment (a
                // `#` would swallow a semicolon list into one comment)
                // and `wait` keeps the bash alive, so the marker — in
                // the script text, which IS the bash's argv — stays
                // pgrep-visible; `sleep 317` is an unusual duration
                // whose argv only this test runs.
                "command": format!("sleep 317 & sleep 317 & wait # {marker}X"),
                "run_in_background": true,
            }),
        )
        .expect("run handles sessions");
    let task_id = task_id_of(&first);
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) >= 1 && live_matches("sleep 317") >= 1,
        "see the group's bash and its sleep child come up",
    );
    let killed = output
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({ "task_id": task_id, "kill": true }),
        )
        .expect("task_output handles sessions");
    assert!(
        text_of(&killed).contains("status: killed"),
        "the kill reports the task killed: {killed:?}"
    );
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) == 0 && live_matches("sleep 317") == 0,
        "reap the bash AND its sleep child (the whole group)",
    );
}

/// RED (pc6): a stack without the background seam must not pretend —
/// the call refuses BEFORE dispatch (nothing executed, no dispatch
/// marker), never silently runs the command in the foreground.
#[test]
fn run_in_background_without_a_registry_refuses_before_dispatch() {
    let ledger = Arc::new(RecordingLedger::default());
    let (tool, session) = real_run(&ledger, None);
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({ "command": "echo never", "run_in_background": true }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::Failed {
            error: Error::InvalidInput { .. },
            ..
        } => {}
        other => panic!("expected an invalid-input refusal, got {other:?}"),
    }
    let text = text_of(&outcome);
    assert!(
        text.contains("background execution is not available"),
        "the refusal names the missing seam: {text}"
    );
    assert!(
        text.contains("nothing was executed"),
        "the refusal is honest about not running: {text}"
    );
    assert_eq!(
        ledger.steps(),
        vec!["begin", "settle"],
        "refused before dispatch: no marker, one failure settlement"
    );
}

/// RED (pc6): without the flag, everything stands exactly as before —
/// the foreground path settles its exit receipt (`kind: exit`) and
/// nothing is backgrounded even with the registry mounted.
#[test]
fn zero_background_tasks_is_identical() {
    let ledger = Arc::new(RecordingLedger::default());
    let (registry, _engine) = shell_registry();
    let (tool, session) = real_run(&ledger, Some(registry));
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({ "command": "echo plain" }),
        )
        .expect("run handles sessions");
    let text = text_of(&outcome);
    assert!(text.starts_with("exit: 0"), "exit code first: {text}");
    assert!(text.contains("plain"), "the output tail follows: {text}");
    match one_settlement(ledger.as_ref()) {
        EffectStatus::Succeeded { receipt } => {
            assert_eq!(
                receipt.kind, "exit",
                "the foreground receipt kind: {receipt:?}"
            );
        }
        other => panic!("the foreground run settles as always, got {other:?}"),
    }
    assert_eq!(ledger.steps(), vec!["begin", "mark", "settle"]);
}

/// The task id out of a backgrounded run's structured value.
fn task_id_of(outcome: &ToolOutcome) -> String {
    let ToolOutcome::Succeeded { value, .. } = outcome else {
        panic!("expected a succeeded run, got {outcome:?}");
    };
    value["task_id"]
        .as_str()
        .expect("the task id rides in the value")
        .to_owned()
}

/// The real shell registry for the tests above: the engine and its
/// background registry over it.
fn shell_registry() -> (Arc<dyn BackgroundRegistry>, Arc<TerminalService>) {
    let engine = Arc::new(TerminalService::default());
    let registry: Arc<dyn BackgroundRegistry> =
        Arc::new(BackgroundTaskRegistry::new(Arc::clone(&engine)));
    (registry, engine)
}
