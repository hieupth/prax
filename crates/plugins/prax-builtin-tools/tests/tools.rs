//! Integration tests for the builtin tools: find/search/view plus the
//! run tool's guard chain, ledger settlement, presentation, and
//! session-keyed shell persistence (against the real engine).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{
    Always, FindTool, RunTool, SearchTool, ViewTool, WorkspaceRoot, WriteTool,
};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Risk};
use prax_contract::error::Error;
use prax_contract::sandbox::{EnforcementReport, SandboxError, SandboxMode, SandboxPreflight};
use prax_contract::session::{SessionId, SessionStore};
use prax_contract::terminal::{TerminalExecutor, TerminalFailure, TerminalOutput};
use prax_contract::tool::{ToolImpl, ToolOutcome};
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_permission_policy::{LivePolicy, PermissionPolicyService};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore};

// ---------- fixtures ----------

/// A workspace tree:
/// ```text
/// src/main.rs      — mentions `fn main`
/// src/lib.rs       — plain
/// docs/note.md     — mentions `needle`
/// target/junk.rs   — gitignored, must never surface
/// .hidden.rs       — hidden, must never surface
/// ```
fn fixture(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("prax-builtin-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::create_dir_all(root.join("docs")).expect("mkdir docs");
    std::fs::create_dir_all(root.join("target")).expect("mkdir target");
    std::fs::write(root.join(".gitignore"), "target/\n").expect("gitignore");
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .expect("main");
    std::fs::write(root.join("src/lib.rs"), "pub fn nothing() {}\n").expect("lib");
    std::fs::write(root.join("docs/note.md"), "the needle is here\n").expect("note");
    std::fs::write(root.join("target/junk.rs"), "fn ignored() {}\n").expect("junk");
    std::fs::write(root.join(".hidden.rs"), "fn hidden() {}\n").expect("hidden");
    root
}

fn succeeded_text(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            _ => panic!("no text block in success"),
        },
        other => panic!("expected success, got {other:?}"),
    }
}

fn failed_text(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failed { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            _ => panic!("no text block in failure"),
        },
        other => panic!("expected failure, got {other:?}"),
    }
}

// ---------- find ----------

#[test]
fn find_matches_rust_files_and_honors_gitignore() {
    let root = fixture("find");
    let tool = FindTool::new(WorkspaceRoot::new(root));
    let text = succeeded_text(tool.invoke(serde_json::json!({ "pattern": "**/*.rs" })));
    assert!(text.contains("src/lib.rs"), "lib listed: {text}");
    assert!(text.contains("src/main.rs"), "main listed: {text}");
    assert!(
        !text.contains("junk"),
        "gitignored target/ excluded: {text}"
    );
    assert!(!text.contains("hidden"), "hidden file excluded: {text}");
    assert!(text.contains("2 file(s)"), "counted X of Y: {text}");
}

#[test]
fn find_rejects_bad_glob_with_feedback() {
    let tool = FindTool::new(WorkspaceRoot::new(fixture("findbad")));
    let text = failed_text(&tool.invoke(serde_json::json!({ "pattern": "[unclosed" })));
    assert!(
        text.contains("not a valid glob"),
        "says why and what to do: {text}"
    );
}

#[test]
fn find_no_match_says_so() {
    let tool = FindTool::new(WorkspaceRoot::new(fixture("findnone")));
    let text = failed_text(&tool.invoke(serde_json::json!({ "pattern": "**/*.zzz" })));
    assert!(text.contains("no file matches"), "{text}");
}

// ---------- search ----------

#[test]
fn search_finds_content_with_file_line() {
    let root = fixture("search");
    let tool = SearchTool::new(WorkspaceRoot::new(root));
    let text = succeeded_text(tool.invoke(serde_json::json!({ "pattern": "fn main" })));
    assert!(text.contains("src/main.rs:1:"), "file:line format: {text}");
    assert!(!text.contains("junk"), "gitignored excluded: {text}");
}

#[test]
fn search_glob_filter_and_feedback() {
    let root = fixture("searchglob");
    let tool = SearchTool::new(WorkspaceRoot::new(root));
    let text =
        succeeded_text(tool.invoke(serde_json::json!({ "pattern": "needle", "glob": "**/*.md" })));
    assert!(text.contains("docs/note.md:1:"), "{text}");

    let text = failed_text(&tool.invoke(serde_json::json!({ "pattern": "(unclosed" })));
    assert!(text.contains("not a valid regex"), "{text}");

    let text = failed_text(&tool.invoke(serde_json::json!({ "pattern": "definitely-absent" })));
    assert!(text.contains("no line matches"), "{text}");
}

// ---------- view ----------

#[test]
fn view_windows_with_line_numbers_and_count() {
    let root = fixture("view");
    let long = "line\n".repeat(150);
    std::fs::write(root.join("big.txt"), long).expect("big");
    let tool = ViewTool::new(root);
    let text = succeeded_text(tool.invoke(serde_json::json!({ "path": "big.txt" })));
    assert!(text.contains("   1 | line"), "numbered lines: {text}");
    assert!(text.contains("of 150"), "X of Y count: {text}");
    let text = succeeded_text(
        tool.invoke(serde_json::json!({ "path": "big.txt", "start": 145, "end": 150 })),
    );
    assert!(text.contains(" 145 | line"), "window honored: {text}");
}

// ---------- run: guard chain, settlement, presentation ----------

/// A scripted terminal seam: records every (agent, command) it received
/// and answers from a queue.
struct StubExecutor {
    calls: Mutex<Vec<(String, String)>>,
    answer: TerminalOutput,
}

impl TerminalExecutor for StubExecutor {
    fn run(
        &self,
        agent: &prax_contract::session::AgentId,
        command: &str,
        _timeout: Duration,
    ) -> Result<TerminalOutput, TerminalFailure> {
        self.calls
            .lock()
            .expect("stub lock poisoned")
            .push((agent.0.to_string(), command.to_owned()));
        Ok(self.answer.clone())
    }
}

fn stub(exit: i32, output: &str) -> Arc<StubExecutor> {
    Arc::new(StubExecutor {
        calls: Mutex::new(Vec::new()),
        answer: TerminalOutput {
            output: output.to_owned(),
            exit_code: Some(exit),
            timed_out: false,
            truncated: false,
            cancelled: false,
        },
    })
}

/// The stub wearing the contract seam, for call sites that hand the
/// tool a trait object while the test keeps the typed handle.
fn stub_seam(executor: Arc<StubExecutor>) -> Arc<dyn TerminalExecutor> {
    executor
}

struct Rig {
    approval: Arc<ApprovalService>,
    checkpoint: Arc<CheckpointPolicyService>,
    session: SessionId,
}

fn rig() -> Rig {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let now = prax_sessions::core::now_millis();
    let session = sessions.create(None, now).expect("session").id();
    Rig {
        approval: Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        checkpoint: Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
        session,
    }
}

fn policy_service(effect: Effect) -> Arc<PermissionPolicyService> {
    Arc::new(PermissionPolicyService {
        policy: Arc::new(Policy::from_rules(
            vec![Rule::exact("builtin/run", effect)],
            Effect::Deny,
        )),
    })
}

fn run_with(rig: &Rig, effect: Effect, executor: Arc<StubExecutor>) -> RunTool {
    RunTool::new(
        executor,
        policy_service(effect),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    )
}

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under a throwaway agent and token.
fn run_ctx(session: &SessionId) -> prax_contract::tool::ToolContext {
    prax_contract::tool::ToolContext {
        session: SessionId(session.0),
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

#[test]
fn run_allowed_executes_with_session_keyed_context() {
    let rig = rig();
    let executor = stub(0, "hello\n");
    let tool = run_with(&rig, Effect::Allow, Arc::clone(&executor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hello" }),
        )
        .expect("run handles sessions");
    let text = succeeded_text(outcome);
    assert!(text.starts_with("exit: 0"), "exit code first: {text}");
    assert!(text.contains("hello"), "{text}");
    // The shell context is keyed by the SESSION: persistence across
    // calls of one conversation depends on exactly this key.
    let calls = executor.calls.lock().expect("stub lock poisoned");
    assert_eq!(calls[0].0, rig.session.0.to_string(), "session-keyed shell");
}

/// RED (pc2-redaction): a secret-shaped value the session exported (or
/// the operator environment carried) must never reach the transcript
/// verbatim — the output text masks it with `[redacted]`. The policy
/// verdict still sees the REAL command (the allowlist matches what
/// runs); only what is presented is masked.
#[test]
fn secrets_are_redacted_from_run_output() {
    let tracked = rig();
    // ONE redactor shared by every call of the session, exactly like
    // the plugin mounts one at apply time: the first call's tracked
    // export must be visible to the second call's output masking.
    let redactor = Arc::new(prax_builtin_tools::Redactor::empty());
    let executor = stub(0, "");
    let tool = run_with(&tracked, Effect::Allow, executor);
    tool.attach_redactor(Arc::clone(&redactor));
    // The tracked export: a secret-shaped literal the session ran.
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&tracked.session),
            &serde_json::json!({ "command": "export FOO_TOKEN=abc123" }),
        )
        .expect("run handles sessions");
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    // A later command's output carries the value — the transcript must
    // not.
    let executor = stub(0, "token is abc123\n");
    let tool = run_with(&tracked, Effect::Allow, executor);
    tool.attach_redactor(Arc::clone(&redactor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&tracked.session),
            &serde_json::json!({ "command": "echo $FOO_TOKEN" }),
        )
        .expect("run handles sessions");
    let text = succeeded_text(outcome);
    assert!(
        text.contains("token is [redacted]"),
        "the captured value is masked: {text}"
    );
    assert!(
        !text.contains("abc123"),
        "the raw value never appears: {text}"
    );

    // The operator-level capture masks in EVERY session: a value the
    // operator environment carried at capture time, without any
    // session-tracked export.
    let redactor = Arc::new(prax_builtin_tools::Redactor::with_secrets(&["abc123"]));
    let fresh = rig();
    let executor = stub(0, "key=abc123\n");
    let tool = run_with(&fresh, Effect::Allow, executor);
    tool.attach_redactor(Arc::clone(&redactor));
    let text = succeeded_text(
        tool.invoke_with_session(
            &run_ctx(&fresh.session),
            &serde_json::json!({ "command": "printenv FOO_TOKEN" }),
        )
        .expect("run handles sessions"),
    );
    assert!(
        text.contains("exit: 0") && text.contains("key=[redacted]"),
        "operator-level masks: {text}"
    );
    assert!(
        !text.contains("abc123"),
        "the raw value never appears: {text}"
    );
}

#[test]
fn run_denied_by_policy_and_ask_without_decider() {
    let deny_rig = rig();
    let executor = stub(0, "");
    let tool = run_with(&deny_rig, Effect::Deny, Arc::clone(&executor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&deny_rig.session),
            &serde_json::json!({ "command": "rm -rf /" }),
        )
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "denied outright"
    );
    assert!(
        executor
            .calls
            .lock()
            .expect("stub lock poisoned")
            .is_empty(),
        "nothing spawned on deny"
    );

    // Ask without a decider attached => deny-by-default.
    let ask_rig = rig();
    let executor = stub(0, "");
    let tool = run_with(&ask_rig, Effect::Ask, Arc::clone(&executor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&ask_rig.session),
            &serde_json::json!({ "command": "cargo build" }),
        )
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "ask without decider denies"
    );
    assert!(
        executor
            .calls
            .lock()
            .expect("stub lock poisoned")
            .is_empty(),
        "nothing spawned on unanswered ask"
    );
}

#[test]
fn run_ask_with_decider_allow_once_executes() {
    let rig = rig();
    let executor = stub(0, "built\n");
    let tool = run_with(&rig, Effect::Ask, Arc::clone(&executor));
    tool.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "cargo build" }),
        )
        .expect("run handles sessions");
    let text = succeeded_text(outcome);
    assert!(text.contains("built"), "{text}");
}

#[test]
fn run_nonzero_exit_fails_but_shows_output_tail() {
    let rig = rig();
    let long: String = "x".repeat(5000);
    let executor = stub(1, &long);
    let tool = run_with(&rig, Effect::Allow, Arc::clone(&executor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "false" }),
        )
        .expect("run handles sessions");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "nonzero exit settles failed"
    );
    let text = failed_text(&outcome);
    assert!(text.starts_with("exit: 1"), "{text}");
    assert!(
        text.contains("truncated to last 4000 chars"),
        "bounded tail: {text}"
    );
}

// ---------- run: argument validation is honest, never silent ----------

#[test]
fn run_rejects_an_empty_command_with_invalid_argument_feedback() {
    let rig = rig();
    let executor = stub(0, "");
    let tool = run_with(&rig, Effect::Allow, Arc::clone(&executor));
    for command in ["", "   \t "] {
        let outcome = tool
            .invoke_with_session(
                &run_ctx(&rig.session),
                &serde_json::json!({ "command": command }),
            )
            .expect("run handles sessions");
        assert!(
            matches!(
                &outcome,
                ToolOutcome::Failed {
                    error: Error::InvalidInput { .. },
                    ..
                }
            ),
            "an empty command is invalid input, not a run: {outcome:?}"
        );
        assert!(failed_text(&outcome).contains("command"), "{command:?}");
    }
    assert!(
        executor
            .calls
            .lock()
            .expect("stub lock poisoned")
            .is_empty(),
        "nothing ran for an empty command"
    );
}

#[test]
fn run_rejects_malformed_and_over_ceiling_timeouts_with_feedback() {
    // Regression: -1 / "banana" used to SILENTLY fall back to the
    // 120 s default and the ceiling was silently clamped — the model
    // never learned its request was not honored.
    let rig = rig();
    let executor = stub(0, "");
    let tool = run_with(&rig, Effect::Allow, Arc::clone(&executor));
    for timeout_ms in [
        serde_json::json!(-1),
        serde_json::json!("banana"),
        serde_json::json!(1.5),
        serde_json::json!(600_001),
    ] {
        let outcome = tool
            .invoke_with_session(
                &run_ctx(&rig.session),
                &serde_json::json!({ "command": "echo hi", "timeout_ms": timeout_ms }),
            )
            .expect("run handles sessions");
        assert!(
            matches!(
                &outcome,
                ToolOutcome::Failed {
                    error: Error::InvalidInput { .. },
                    ..
                }
            ),
            "timeout_ms {timeout_ms} must return invalid-argument feedback, got {outcome:?}"
        );
    }
    // The exact ceiling is legal, and only legal calls reach the shell.
    let ok = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hi", "timeout_ms": 600_000 }),
        )
        .expect("run handles sessions");
    assert!(matches!(ok, ToolOutcome::Succeeded { .. }));
    assert_eq!(
        executor.calls.lock().expect("stub lock poisoned").len(),
        1,
        "only the legal call dispatched"
    );
}

// ---------- run: the approval digest must be a stable published algorithm ----------

/// A decider that records the operation hash it was asked about.
struct Capture(Arc<Mutex<Option<String>>>);

impl ApprovalDecider for Capture {
    fn decide(&self, ask: &ApprovalAsk) -> ApprovalDecision {
        self.0
            .lock()
            .expect("capture lock poisoned")
            .replace(ask.operation_hash.clone());
        ApprovalDecision::Reject
    }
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

#[test]
fn run_operation_hash_is_a_stable_published_digest() {
    // Regression: the hash binds durable approval events and ledger
    // intents, but std's DefaultHasher is randomized PER PROCESS — a
    // new digest every restart makes cross-run audit correlation
    // meaningless. The decider must observe exactly the published
    // FNV-1a digest of the command.
    let rig = rig();
    let executor = stub(0, "");
    let tool = run_with(&rig, Effect::Ask, Arc::clone(&executor));
    let observed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    tool.attach_decider(Arc::new(Capture(Arc::clone(&observed))));
    let _ = tool.invoke_with_session(
        &run_ctx(&rig.session),
        &serde_json::json!({ "command": "cargo build" }),
    );
    let seen = observed
        .lock()
        .expect("capture lock poisoned")
        .clone()
        .expect("the decider saw the ask");
    assert_eq!(
        seen,
        fnv1a64_hex("cargo build"),
        "the digest is FNV-1a of the exact command"
    );
}

// ---------- run: the ask's risk tier is the max over the simple commands ----------

/// A decider that records the risk tier of the ask it saw.
struct CaptureRisk(Arc<Mutex<Option<Risk>>>);

impl ApprovalDecider for CaptureRisk {
    fn decide(&self, ask: &ApprovalAsk) -> ApprovalDecision {
        self.0
            .lock()
            .expect("capture lock poisoned")
            .replace(ask.risk);
        ApprovalDecision::Reject
    }
}

/// RED (risk-tier, LOW): the ask's tier rated only the FIRST command
/// head — `echo hi; rm -rf target-dir` was presented as `low` while
/// `rm -rf target-dir` alone presents `high`. The tier must be the
/// MAXIMUM over the line's simple commands, split through the
/// verdict-policy seam the guard chain already resolves; a policy
/// that does not implement the split keeps the whole-line tier.
/// Presentation only — the ask still fires either way.
#[test]
fn run_ask_risk_tier_is_the_maximum_over_the_simple_commands() {
    let rig = rig();
    let tool = RunTool::new(
        stub(0, ""),
        Arc::new(LivePolicy::new(Policy::from_rules(
            vec![Rule::exact("builtin/run", Effect::Ask)],
            Effect::Deny,
        ))),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let observed: Arc<Mutex<Option<Risk>>> = Arc::new(Mutex::new(None));
    tool.attach_decider(Arc::new(CaptureRisk(Arc::clone(&observed))));
    let _ = tool.invoke_with_session(
        &run_ctx(&rig.session),
        &serde_json::json!({ "command": "echo hi; rm -rf target-dir" }),
    );
    let seen = (*observed.lock().expect("capture lock poisoned")).expect("the compound line asked");
    assert_eq!(
        seen,
        Risk::High,
        "a compound line presents its worst part, not its head: {seen:?}"
    );

    let _ = tool.invoke_with_session(
        &run_ctx(&rig.session),
        &serde_json::json!({ "command": "echo hi; echo bye" }),
    );
    let seen = (*observed.lock().expect("capture lock poisoned")).expect("the control asked too");
    assert_eq!(
        seen,
        Risk::Low,
        "an innocent compound line stays Low: {seen:?}"
    );
}

// ---------- run: settlement vocabulary matches what actually happened ----------

#[test]
fn run_ledger_refusal_settles_failed_not_unknown() {
    // Regression: a refusal to open the ledger transaction happens
    // BEFORE anything dispatched, yet settled as UnknownEffect —
    // "dispatch may have happened, never retry". Nothing ran; the
    // honest settlement is Failed with the story attached.
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let ghost = SessionId(uuid::Uuid::new_v4()); // never created in the store
    let tool = RunTool::new(
        stub(0, ""),
        policy_service(Effect::Allow),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&ghost),
            &serde_json::json!({ "command": "echo hi" }),
        )
        .expect("run handles sessions");
    match outcome {
        ToolOutcome::Failed {
            error: Error::Internal { .. },
            content,
        } => {
            let Some(prax_contract::llm::ContentBlock::Text { text }) = content.first() else {
                panic!("expected a diagnostic text block, got {content:?}");
            };
            assert!(text.contains("ledger"), "names the refusing ledger: {text}");
            assert!(
                text.contains("nothing was executed"),
                "states that nothing ran: {text}"
            );
        }
        other => panic!("expected Failed(Internal), got {other:?}"),
    }
}

#[test]
fn run_sessionless_invoke_is_invalid_not_a_policy_denial() {
    // Regression: the plain invoke() settled as SecurityDenied — a
    // FAKE policy verdict. A session-less call is an invalid way to
    // reach this tool; the error must say exactly what is missing.
    let tool = run_with(&rig(), Effect::Deny, stub(0, ""));
    let outcome = tool.invoke(serde_json::json!({ "command": "echo hi" }));
    assert!(
        matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                ..
            }
        ),
        "session-less invoke is invalid input, not SecurityDenied: {outcome:?}"
    );
    assert!(
        failed_text(&outcome).contains("session"),
        "says what is actually missing: {outcome:?}"
    );
}

// ---------- view: windows through files past the old hard size limit ----------

#[test]
fn view_windows_through_files_over_the_old_size_dead_end() {
    // Regression: ~640 KiB used to be refused outright ("use read with
    // a window instead") while read refused >512 KiB too and had no
    // window — a dead end no shipped tool could open. view now windows
    // through it, and states exactly what it showed.
    let root = fixture("viewbig");
    let line = "0123456789abcdef0123456789abcde\n"; // 32 bytes
    std::fs::write(root.join("big.log"), line.repeat(20_000)).expect("big log");
    let tool = ViewTool::new(root);

    let head = succeeded_text(tool.invoke(serde_json::json!({ "path": "big.log" })));
    assert!(head.contains("   1 | "), "numbered from the top: {head}");
    assert!(
        head.contains("of 20000"),
        "exact count once the scan fits the cap: {head}"
    );

    let deep =
        succeeded_text(tool.invoke(serde_json::json!({ "path": "big.log", "start": 19_900 })));
    assert!(deep.contains("19900 |"), "a deep window lands: {deep}");
    assert!(deep.contains("of 20000"), "exact total: {deep}");
}

#[test]
fn view_is_honest_when_a_window_reaches_past_the_scan_cap() {
    // 200 lines x 100_000 bytes ≈ 20 MB: the first window alone trips
    // the scan cap partway, so the tool reports the range it ACTUALLY
    // showed plus the next `start`; a window past the cap is refused
    // with the honest reason instead of a fake success or a lie.
    let root = fixture("viewcap");
    let line = format!("{}\n", "x".repeat(99_999));
    std::fs::write(root.join("wide.log"), line.repeat(200)).expect("wide log");
    let tool = ViewTool::new(root);

    let head = succeeded_text(tool.invoke(serde_json::json!({ "path": "wide.log" })));
    assert!(
        head.contains("of at least") && head.contains("more lines follow"),
        "partial window, honest count and continuation: {head}"
    );

    let outcome = tool.invoke(serde_json::json!({ "path": "wide.log", "start": 200 }));
    let text = failed_text(&outcome);
    assert!(
        text.contains("stopped after scanning") && text.contains("8388608"),
        "names the cap and the honest reason: {text}"
    );
}

// ---------- w2b: the sandbox slot is consumed or its absence is stated ----------

/// A sandbox test double wearing the contract seam: answers every
/// command with the M1 unconfined report and records what it was asked
/// (in `asked`, which the test keeps a handle on).
struct UnconfinedSandbox {
    asked: Arc<Mutex<Vec<String>>>,
}

impl SandboxPreflight for UnconfinedSandbox {
    fn preflight_command(&self, command: &str) -> Result<EnforcementReport, SandboxError> {
        self.asked
            .lock()
            .expect("sandbox lock poisoned")
            .push(command.to_owned());
        Ok(EnforcementReport {
            enforced: false,
            details: "unconfined by explicit operator opt-in; OS isolation is NOT enforced"
                .to_owned(),
            evidence: serde_json::json!({
                "mode": "unconfined",
                "operator_opt_in": true,
                "enforcement": "none",
                "command": command,
            }),
        })
    }
}

/// A sandbox that cannot answer for any execution: it fails closed
/// with the contract's own refusal vocabulary instead of downgrading.
struct RefusingSandbox;

impl SandboxPreflight for RefusingSandbox {
    fn preflight_command(&self, _command: &str) -> Result<EnforcementReport, SandboxError> {
        Err(SandboxError::NotEnforceable {
            mode: SandboxMode::Unconfined,
        })
    }
}

/// A rig that keeps the session store reachable, so the tests can read
/// what the checkpoint ledger actually recorded.
struct LedgerRig {
    approval: Arc<ApprovalService>,
    checkpoint: Arc<CheckpointPolicyService>,
    sessions: Arc<dyn SessionStore>,
    session: SessionId,
}

fn ledger_rig() -> LedgerRig {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let now = prax_sessions::core::now_millis();
    let session = sessions.create(None, now).expect("session").id();
    LedgerRig {
        approval: Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        checkpoint: Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
        sessions,
        session,
    }
}

/// The settlement status recorded for the (single) operation of the rig
/// session's ledger.
fn settled_status(rig: &LedgerRig) -> prax_contract::error::EffectStatus {
    use prax_contract::session::{OperationEvent, SessionEventData};
    let handle = rig.sessions.open(&rig.session).expect("the session opens");
    handle
        .events(None)
        .into_iter()
        .find_map(|event| match event.data {
            SessionEventData::Operation(OperationEvent::Settled { status, .. }) => Some(status),
            _ => None,
        })
        .expect("one settled operation in the ledger")
}

#[test]
fn run_with_sandbox_mounted_records_preflight_evidence_in_the_ledger() {
    // The sandbox was a REQUIRED profile service nobody consumed: runs
    // executed with full host authority and no evidence ever landed.
    // With the slot mounted, the success settlement's checkpoint
    // receipt must carry the preflight evidence (kind "sandbox") — the
    // honest M1 answer included — and the output carries no absence
    // note, because enforcement is mounted.
    let rig = ledger_rig();
    let executor: Arc<dyn TerminalExecutor> = stub(0, "out\n");
    let tool = RunTool::new(
        executor,
        policy_service(Effect::Allow),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let asked: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    tool.attach_sandbox(Arc::new(UnconfinedSandbox {
        asked: Arc::clone(&asked),
    }));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hi" }),
        )
        .expect("run handles sessions");
    let text = succeeded_text(outcome);
    assert!(
        !text.contains("no sandbox enforcement mounted"),
        "a mounted sandbox is not reported as absent: {text}"
    );
    assert_eq!(
        *asked.lock().expect("sandbox lock poisoned"),
        vec!["echo hi".to_owned()],
        "the mounted sandbox preflighted exactly the command, through the seam"
    );
    let settled = settled_status(&rig);
    let prax_contract::error::EffectStatus::Succeeded { receipt } = settled else {
        panic!("expected a settled success, got {settled:?}");
    };
    assert_eq!(
        receipt.kind, "sandbox",
        "the receipt names the enforcement evidence: {receipt:?}"
    );
    assert_eq!(
        receipt.evidence["enforced"],
        serde_json::Value::Bool(false),
        "the M1 answer is honest about NOT enforcing: {receipt:?}"
    );
    assert_eq!(
        receipt.evidence["evidence"]["command"], "echo hi",
        "the evidence names exactly what was preflighted: {receipt:?}"
    );
    assert_eq!(
        receipt.evidence["exit_code"],
        serde_json::Value::Number(serde_json::Number::from(0)),
        "the receipt still proves the observed outcome: {receipt:?}"
    );
}

#[test]
fn sandbox_refusal_settles_failed_with_the_reason_and_never_spawns() {
    // A sandbox that cannot answer for the execution fails closed: the
    // command must not spawn, the ledger must settle the operation as
    // failed with the sandbox's own reason (SecurityDenied semantics),
    // and the model must be told nothing was executed.
    let rig = ledger_rig();
    let stubbed = stub(0, "should never run");
    let executor = stub_seam(Arc::clone(&stubbed));
    let tool = RunTool::new(
        executor,
        policy_service(Effect::Allow),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    tool.attach_sandbox(Arc::new(RefusingSandbox));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "rm -rf /" }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::Failed {
            error: Error::SecurityDenied { policy },
            content,
        } => {
            assert!(
                policy.0.contains("sandbox preflight refused"),
                "names the refusing layer: {}",
                policy.0
            );
            assert!(
                policy.0.contains("no silent downgrade"),
                "carries the sandbox's own reason: {}",
                policy.0
            );
            let text = match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("expected a text block, got {other:?}"),
            };
            assert!(
                text.contains("nothing was executed"),
                "states the command never ran: {text}"
            );
        }
        other => panic!("expected a SecurityDenied failure, got {other:?}"),
    }
    assert!(
        stubbed.calls.lock().expect("stub lock poisoned").is_empty(),
        "a refused command never spawns"
    );
    assert!(
        matches!(
            settled_status(&rig),
            prax_contract::error::EffectStatus::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "the ledger holds the failed settlement with the sandbox reason"
    );
}

#[test]
fn boot_without_sandbox_prints_the_absence_note_in_run_output() {
    const NOTE: &str = "[prax] note: no sandbox enforcement mounted";
    // The sandbox is a REQUIRED profile service, but `run` resolved the
    // slot never — commands executed with full host authority and no
    // evidence ever landed. A posture that legitimately runs
    // unsandboxed must still SAY so, once per call, in the run output.
    let rig = rig();
    let executor = stub(0, "hello\n");
    let tool = run_with(&rig, Effect::Allow, executor); // no sandbox attached
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hello" }),
        )
        .expect("run handles sessions");
    let text = succeeded_text(outcome);
    assert!(
        text.contains(NOTE),
        "the missing enforcement is stated, not silent: {text}"
    );
    assert!(
        text.trim_end().ends_with(NOTE),
        "the note is the short suffix line of the run output: {text}"
    );
    assert_eq!(
        text.matches(NOTE).count(),
        1,
        "stated exactly once per call: {text}"
    );
}

// ---------- run: persistence against the REAL engine ----------

/// Adapter: the concrete engine wearing the contract seam, exactly like
/// the terminal plugin's private adapter at publication time.
struct EngineSeam {
    engine: Arc<prax_shell::terminal::TerminalService>,
}

impl TerminalExecutor for EngineSeam {
    fn run(
        &self,
        agent: &prax_contract::session::AgentId,
        command: &str,
        timeout: Duration,
    ) -> Result<TerminalOutput, TerminalFailure> {
        let outcome = self
            .engine
            .run(agent, command, timeout)
            .map_err(|error| TerminalFailure::Spawn(error.to_string()))?;
        Ok(TerminalOutput {
            output: outcome.output,
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
            truncated: outcome.truncated,
            cancelled: outcome.cancelled,
        })
    }
}

#[test]
fn run_cd_persists_across_calls_of_one_session() {
    let rig = rig();
    let base = fixture("persist");
    let engine = Arc::new(prax_shell::terminal::TerminalService::with_default_cwd(
        &base,
    ));
    let tool = RunTool::new(
        Arc::new(EngineSeam { engine }),
        policy_service(Effect::Allow),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let cd = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "cd src" }),
        )
        .expect("run handles sessions");
    assert!(matches!(cd, ToolOutcome::Succeeded { .. }), "cd ran");
    let pwd = succeeded_text(
        tool.invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "pwd" }),
        )
        .expect("run handles sessions"),
    );
    assert!(
        pwd.contains("src"),
        "cwd persisted across calls (session-keyed context): {pwd}"
    );
}

// ---------- schema hygiene: a tool advertises ONLY what it reads ----------
// Regression: a shared kitchen-sink schema once made search/view/find
// advertise `command`; models tried to execute commands through them,
// concluded the environment was broken, and gave up (scenarios 7/10).

#[test]
fn schemas_advertise_exactly_their_own_parameters() {
    use prax_tools::registry::ToolImpl;
    let root_path = std::env::temp_dir().join("prax-schema-hygiene");
    let root = WorkspaceRoot::new(root_path.clone());

    let run = RunTool::new(
        Arc::new(StubExecutor {
            calls: Mutex::new(Vec::new()),
            answer: TerminalOutput {
                output: String::new(),
                exit_code: Some(0),
                timed_out: false,
                truncated: false,
                cancelled: false,
            },
        }),
        policy_service(Effect::Allow),
        rig_approval(),
        rig_checkpoint(),
    );
    let schema = serde_json::to_value(&run.definition().parameters).expect("serialize");
    let props = &schema["properties"];
    assert!(props.get("command").is_some(), "run has command");
    assert!(
        props.get("path").is_none(),
        "run must NOT advertise path: {props}"
    );
    assert!(
        props.get("pattern").is_none(),
        "run must NOT advertise pattern"
    );

    let find = FindTool::new(WorkspaceRoot::new(root_path.clone()));
    let schema = serde_json::to_value(&find.definition().parameters).expect("serialize");
    let props = &schema["properties"];
    assert!(props.get("pattern").is_some(), "find has pattern");
    assert!(
        props.get("command").is_none(),
        "find must NOT advertise command: {props}"
    );

    let search = SearchTool::new(WorkspaceRoot::new(root_path.clone()));
    let schema = serde_json::to_value(&search.definition().parameters).expect("serialize");
    let props = &schema["properties"];
    assert!(props.get("pattern").is_some(), "search has pattern");
    assert!(
        props.get("command").is_none(),
        "search must NOT advertise command: {props}"
    );

    let view = ViewTool::new(root_path);
    let schema = serde_json::to_value(&view.definition().parameters).expect("serialize");
    let props = &schema["properties"];
    assert!(props.get("path").is_some(), "view has path");
    assert!(
        props.get("command").is_none(),
        "view must NOT advertise command: {props}"
    );
    let _ = root;
}

fn rig_approval() -> std::sync::Arc<prax_approval::approval::ApprovalService> {
    let sink: std::sync::Arc<dyn prax_sessions::core::EventSink> =
        std::sync::Arc::new(prax_sessions::core::InMemorySink::new());
    let sessions = std::sync::Arc::new(prax_sessions::core::SessionCore::new(sink));
    std::sync::Arc::new(prax_approval::approval::ApprovalService::new(sessions))
}

fn rig_checkpoint() -> std::sync::Arc<prax_sessions::checkpoint::CheckpointPolicyService> {
    let sink: std::sync::Arc<dyn prax_sessions::core::EventSink> =
        std::sync::Arc::new(prax_sessions::core::InMemorySink::new());
    let sessions = std::sync::Arc::new(prax_sessions::core::SessionCore::new(sink));
    std::sync::Arc::new(prax_sessions::checkpoint::CheckpointPolicyService::new(
        sessions,
    ))
}

// ---------- red-team residuals: settlement truth, write bound ----------

/// RED-TEAM: a non-zero exit used to settle as a vacuous `InvalidInput`
/// ("command did not succeed") — a malformed-ARGUMENT verdict for work
/// whose arguments were legal, which told the model its call shape was
/// wrong instead of that the work failed. The settlement now carries
/// the honest `ExecutionFailed` error with the status code, and the
/// visible body still leads with `exit:`.
#[test]
fn run_non_zero_exit_is_execution_failed_not_invalid_input() {
    let rig = rig();
    let executor = stub(7, "boom\n");
    let tool = run_with(&rig, Effect::Allow, Arc::clone(&executor));
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "exit 7" }),
        )
        .expect("run handles sessions");
    match outcome {
        ToolOutcome::Failed { error, content } => {
            let message = error.to_string();
            assert_eq!(
                message, "execution failed with exit code 7",
                "the settlement names the real failure: {message}"
            );
            let text = match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("no text block, got {other:?}"),
            };
            assert!(text.starts_with("exit: 7"), "exit code first: {text}");
        }
        other => panic!("expected a failed settlement, got {other:?}"),
    }
}

/// RED-TEAM: `write` content used to be unbounded — one call could
/// balloon the workspace (or the tmp partition) with a single fat
/// argument. Over the cap is invalid-argument feedback naming the
/// bound, and nothing is written.
#[test]
fn write_refuses_content_over_the_one_mib_cap() {
    let root = fixture("write-cap");
    let rig = rig();
    let tool = WriteTool::new(
        WorkspaceRoot::new(root.clone()),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/write", Effect::Allow)],
                Effect::Deny,
            )),
        }),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let fat = "x".repeat(1024 * 1024 + 1);
    let text = failed_text(
        &tool
            .invoke_with_session(
                &run_ctx(&rig.session),
                &serde_json::json!({ "path": "fat.txt", "content": fat }),
            )
            .expect("write handles session-aware calls"),
    );
    assert!(text.contains("over the 1048576 byte cap"), "{text}");
    assert!(!root.join("fat.txt").exists(), "nothing was written");
}

/// RT-4 (critical): `cancel_turn` used to flip the batch token while `run`
/// kept the command running to completion — the cancel returned at once
/// and the turn settled minutes later. The tool now hands the token to
/// the executor: the command is killed where it stands, the call returns
/// promptly, and the ledger settles CANCELLED — an observed kill, not an
/// unknown effect.
#[test]
fn cancel_mid_command_interrupts_the_run_and_settles_cancelled() {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let now = prax_sessions::core::now_millis();
    let session = sessions.create(None, now).expect("session").id();
    let tool = RunTool::new(
        Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
            engine: Arc::new(prax_shell::terminal::TerminalService::default()),
        }),
        policy_service(Effect::Allow),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    let token = prax_contract::tool::CancellationToken::new();
    let ctx = prax_contract::tool::ToolContext {
        session: SessionId(session.0),
        agent: prax_contract::session::AgentId(session.0),
        cancellation: token.clone(),
    };
    let started = std::time::Instant::now();
    let runner = std::thread::spawn(move || {
        tool.invoke_with_session(&ctx, &serde_json::json!({ "command": "sleep 5" }))
    });
    std::thread::sleep(Duration::from_millis(200));
    token.cancel();
    let outcome = runner
        .join()
        .expect("the run thread")
        .expect("run handles sessions");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a mid-command cancel must return promptly, took {:?}",
        started.elapsed()
    );
    match &outcome {
        ToolOutcome::Failed {
            error:
                Error::Cancelled {
                    cause: prax_contract::error::CancelCause::Requested,
                },
            content,
        } => {
            let text = match content.first() {
                Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                other => panic!("expected a text block, got {other:?}"),
            };
            assert!(
                text.contains("(cancelled; the command was interrupted)"),
                "the interruption is presented: {text}"
            );
        }
        other => panic!("expected a Cancelled settlement, got {other:?}"),
    }
    let handle = sessions.open(&session).expect("the session opens");
    let settled = handle.events(None).into_iter().any(|event| {
        matches!(
            event.data,
            prax_contract::session::SessionEventData::Operation(
                prax_contract::session::OperationEvent::Settled {
                    status: prax_contract::error::EffectStatus::Failed {
                        error: prax_contract::error::Error::Cancelled { .. },
                    },
                    ..
                }
            )
        )
    });
    assert!(settled, "the ledger holds the Cancelled settlement");
}

// ---------- red-team leftovers: dispatch marker, cancellation reach ----------

/// A sink that refuses exactly one append (the `fail_call`-th, counting
/// from 1) and behaves normally otherwise.
struct FailingSink {
    inner: InMemorySink,
    fail_call: usize,
    calls: std::sync::atomic::AtomicUsize,
}

impl FailingSink {
    fn failing_call(fail_call: usize) -> Self {
        Self {
            inner: InMemorySink::new(),
            fail_call,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl EventSink for FailingSink {
    fn append_lines(
        &self,
        session: SessionId,
        lines: &[String],
    ) -> Result<(), prax_sessions::core::SessionError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if call == self.fail_call {
            return Err(prax_sessions::core::SessionError::Persistence {
                detail: "injected transient append failure".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(
        &self,
        session: SessionId,
    ) -> Result<Vec<String>, prax_sessions::core::SessionError> {
        self.inner.load_lines(session)
    }
}

/// RED-TEAM: a refused dispatch marker settled as `UnknownEffect` —
/// "dispatch may have happened, never retry" — although `run` dispatches
/// strictly AFTER the marker. Nothing ran; the ledger records a failed
/// settlement that says so, and the command never reaches the shell.
#[test]
fn run_dispatch_marker_failure_settles_failed_and_runs_nothing() {
    // Appends: 1 = session header, 2 = intent, 3 = DISPATCHED (refused),
    // 4 = the failed settlement (a transient backend, so it lands).
    let sink: Arc<dyn EventSink> = Arc::new(FailingSink::failing_call(3));
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session")
        .id();
    let executor = stub(0, "ran");
    let tool = RunTool::new(
        Arc::<StubExecutor>::clone(&executor),
        policy_service(Effect::Allow),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&session),
            &serde_json::json!({ "command": "echo hi" }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::UnknownEffect { .. } => panic!(
            "the marker was refused BEFORE dispatch — UnknownEffect contradicts the \
             contract, got {outcome:?}"
        ),
        ToolOutcome::Failed {
            error: Error::Internal { .. },
            ..
        } => {
            let text = failed_text(&outcome);
            assert!(
                text.contains("nothing was executed"),
                "states that nothing ran: {text}"
            );
        }
        other => panic!("expected a failed settlement, got {other:?}"),
    }
    assert!(
        executor
            .calls
            .lock()
            .expect("stub lock poisoned")
            .is_empty(),
        "the command never reached the shell"
    );
}

/// RED-TEAM: the batch token never reached tools that only implement
/// `invoke` — a cancel mid-batch could not stop a long find/search walk,
/// which ran to completion. The executor's path is now session-aware for
/// both walks, and a flipped token ends the walk with a cancelled
/// settlement instead of a prefix of the answer.
#[test]
fn a_cancelled_token_ends_the_find_and_search_walks() {
    let root = fixture("cancel-walk");
    let find = FindTool::new(WorkspaceRoot::new(root.clone()));
    let search = SearchTool::new(WorkspaceRoot::new(root));
    let cancellation = prax_contract::tool::CancellationToken::new();
    cancellation.cancel();
    let ctx = prax_contract::tool::ToolContext {
        session: SessionId(uuid::Uuid::new_v4()),
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        cancellation,
    };
    let outcomes = [
        find.invoke_with_session(&ctx, &serde_json::json!({ "pattern": "**/*.rs" })),
        search.invoke_with_session(&ctx, &serde_json::json!({ "pattern": "fn main" })),
    ];
    for outcome in outcomes {
        let outcome = outcome.expect("the executor path is session-aware for walks");
        assert!(
            matches!(
                &outcome,
                ToolOutcome::Failed {
                    error: Error::Cancelled { .. },
                    ..
                }
            ),
            "a flipped token settles the walk cancelled, got {outcome:?}"
        );
        let text = failed_text(&outcome);
        assert!(text.contains("cancelled"), "{text}");
    }

    // The control: with no token (a direct call) the same walks answer.
    let root = fixture("cancel-walk-control");
    let find = FindTool::new(WorkspaceRoot::new(root.clone()));
    let search = SearchTool::new(WorkspaceRoot::new(root));
    let found = succeeded_text(find.invoke(serde_json::json!({ "pattern": "**/*.rs" })));
    assert!(found.contains("src/main.rs"), "{found}");
    let hits = succeeded_text(search.invoke(serde_json::json!({ "pattern": "fn main" })));
    assert!(hits.contains("src/main.rs:1:"), "{hits}");
}

// ---------- round 3: spawn failure, cancelled presentation, actor attribution ----------

/// A terminal seam whose calls fail before anything could start.
#[derive(Debug)]
struct FailingExecutor(TerminalFailure);

impl TerminalExecutor for FailingExecutor {
    fn run(
        &self,
        _agent: &prax_contract::session::AgentId,
        _command: &str,
        _timeout: Duration,
    ) -> Result<TerminalOutput, TerminalFailure> {
        Err(self.0.clone())
    }
}

/// RED-TEAM: a spawn failure settled as `UnknownEffect` — "dispatch may
/// have happened, never retry" — although the executor answers `Spawn`
/// only when the command NEVER STARTED. Nothing ran, so the effect is
/// observed-not-dispatched: it must settle Failed with the spawn error,
/// and the ledger must hold that settlement (the unknown would forbid a
/// retry that is actually safe).
#[test]
fn a_spawn_failure_settles_failed_nothing_executed_not_unknown() {
    let rig = ledger_rig();
    let tool = RunTool::new(
        Arc::new(FailingExecutor(TerminalFailure::Spawn(
            "no such file".to_owned(),
        ))),
        policy_service(Effect::Allow),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hi" }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::UnknownEffect { .. } => panic!(
            "a spawn that never started is observed-not-dispatched, never \
             unknown: {outcome:?}"
        ),
        ToolOutcome::Failed { .. } => {
            let text = failed_text(&outcome);
            assert!(
                text.contains("cannot start command"),
                "carries the spawn error: {text}"
            );
            assert!(
                text.contains("nothing was executed"),
                "states that nothing ran: {text}"
            );
        }
        other => panic!("expected a failed settlement, got {other:?}"),
    }
    assert!(
        matches!(
            settled_status(&rig),
            prax_contract::error::EffectStatus::Failed {
                error: Error::Internal { .. },
                ..
            }
        ),
        "the ledger holds the failed spawn settlement"
    );
}

/// The boundary of the spawn fix: a WAIT failure means the process DID
/// start and its completion was lost — dispatch really may have taken
/// effect, so the honest outcome stays the `UnknownEffect` a retry is
/// forbidden to guess past.
#[test]
fn a_wait_failure_stays_the_honest_unknown() {
    let rig = ledger_rig();
    let tool = RunTool::new(
        Arc::new(FailingExecutor(TerminalFailure::Wait(
            "reaping lost".to_owned(),
        ))),
        policy_service(Effect::Allow),
        Arc::clone(&rig.approval),
        Arc::clone(&rig.checkpoint),
    );
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "echo hi" }),
        )
        .expect("run handles sessions");
    match &outcome {
        ToolOutcome::UnknownEffect {
            last_observed: Some(receipt),
            ..
        } => {
            assert_eq!(
                receipt.evidence,
                serde_json::Value::String("wait failed: reaping lost".to_owned()),
                "the diagnostic names the lost wait: {receipt:?}"
            );
        }
        other => panic!("expected the honest unknown, got {other:?}"),
    }
}

/// RED-TEAM: a cancelled run presented "exit: killed" — but the kill
/// was OBSERVED as a cancellation (the token flipped, the process group
/// died), and the model reads the header to decide what happened. The
/// header must say `exit: cancelled`.
#[test]
fn a_cancelled_run_presents_exit_cancelled_not_killed() {
    let rig = rig();
    let executor = Arc::new(StubExecutor {
        calls: Mutex::new(Vec::new()),
        answer: TerminalOutput {
            output: String::new(),
            exit_code: None,
            timed_out: false,
            truncated: false,
            cancelled: true,
        },
    });
    let tool = run_with(&rig, Effect::Allow, executor);
    let outcome = tool
        .invoke_with_session(
            &run_ctx(&rig.session),
            &serde_json::json!({ "command": "sleep 5" }),
        )
        .expect("run handles sessions");
    assert!(
        matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::Cancelled { .. },
                ..
            }
        ),
        "a cancel settles cancelled: {outcome:?}"
    );
    let text = failed_text(&outcome);
    assert!(
        text.starts_with("exit: cancelled"),
        "the header names the cancellation: {text}"
    );
    assert!(
        !text.contains("exit: killed"),
        "a cancelled run is never presented as a bare kill: {text}"
    );
}

/// RED-TEAM: the ledger intent attributed every effect to
/// `(AgentId(session.0), session)` — a FABRICATED agent equal to the
/// session. In the gateway flow the agent id differs from the session
/// id, so effects landed under the wrong agent in the audit trail. Two
/// different (agent, session) pairs must produce intents attributed to
/// their OWN agents; the shell key stays session-keyed by design (a
/// different concept).
#[test]
fn ledger_intents_attribute_each_effect_to_its_own_agent() {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session_a = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session a")
        .id();
    let session_b = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session b")
        .id();
    let agent_a = prax_contract::session::AgentId(uuid::Uuid::new_v4());
    let agent_b = prax_contract::session::AgentId(uuid::Uuid::new_v4());
    let executor = stub(0, "");
    let tool = RunTool::new(
        executor,
        policy_service(Effect::Allow),
        Arc::clone(&rig_approval()),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    for (session, agent) in [(&session_a, &agent_a), (&session_b, &agent_b)] {
        let outcome = tool
            .invoke_with_session(
                &prax_contract::tool::ToolContext {
                    session: SessionId(session.0),
                    agent: agent.clone(),
                    cancellation: prax_contract::tool::CancellationToken::new(),
                },
                &serde_json::json!({ "command": "echo hi" }),
            )
            .expect("run handles sessions");
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "the command ran for {agent:?}"
        );
    }
    for (session, agent) in [(&session_a, &agent_a), (&session_b, &agent_b)] {
        let intent = sessions
            .open(session)
            .expect("the session opens")
            .events(None)
            .into_iter()
            .find_map(|event| match event.data {
                prax_contract::session::SessionEventData::Operation(
                    prax_contract::session::OperationEvent::Intent { parent, .. },
                ) => Some(parent),
                _ => None,
            })
            .expect("one intent in the ledger");
        assert_eq!(
            intent.0, *agent,
            "the intent names the REAL calling agent, not the session"
        );
        assert_eq!(
            intent.1, *session,
            "the intent names the session the effect settles through"
        );
    }
}
