//! The serve posture's human gate over persistent mutations, end to end:
//! the shipped serve boot routes `builtin/write` through the approval
//! bridge — an ask nobody answers refuses closed, and an answer
//! (`AllowOnce`, the bridge's human decision) lets the exact write run.
//! RED on the round-4 code, where the serve posture allowed write/edit
//! outright and the file landed unattended.

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax::BootStackBuilder;
use prax::StackConfig;
use prax::contract::auth::CommandId;
use prax::contract::error::Error;
use prax::contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient,
};
use prax::contract::session::{
    AgentRegistrySlot, SessionEventData, SessionHandle, SessionStoreSlot,
};
use prax::contract::tool::ToolOutcome;
use prax_frontend_gateway::GatewayService;
use prax_frontend_gateway::state::ApprovalAnswer;

/// The bridge's answer window: short enough that the unanswered phase
/// refuses promptly, long enough that the in-process answer lands well
/// inside it. The bridge reads it at decide-time, so it must be set
/// before the test's first ask. This test binary's only approval ask
/// comes from this test, so the override cannot race a sibling's ask.
const BRIDGE_TTL_SECS: &str = "PRAX_APPROVAL_BRIDGE_TIMEOUT_SECS";

fn boot_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-serve-write-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir boot dir");
    dir
}

fn serve_config(dir: &Path) -> StackConfig {
    StackConfig {
        gateway: true,
        permissive: false,
        selector: false,
        workspace: dir.to_path_buf(),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    }
}

/// One assistant attempt calling a single tool with raw JSON arguments.
fn tool_call_attempt(name: &str, arguments: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::ToolCall {
            id: prax::contract::tool::ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

/// Replies in push order; past the script it answers "done" so a
/// miscounted script fails loudly instead of hanging.
struct ScriptedAttempts {
    attempts: Mutex<VecDeque<AssembledAttempt>>,
}

impl ScriptedAttempts {
    fn with(attempts: Vec<AssembledAttempt>) -> Self {
        Self {
            attempts: Mutex::new(attempts.into()),
        }
    }
}

impl ModelClient for ScriptedAttempts {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        Box::pin(async move {
            let next = self.attempts.lock().expect("script lock").pop_front();
            Ok(next.unwrap_or_else(|| AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "done".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            }))
        })
    }
}

/// The session's settled tool-call outcomes, in commit order.
fn outcomes(handle: &SessionHandle) -> Vec<ToolOutcome> {
    handle
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

/// Wait until the session has settled at least `wanted` tool calls.
async fn await_settled(handle: &SessionHandle, wanted: usize, what: &str) -> Vec<ToolOutcome> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let settled = outcomes(handle);
        if settled.len() >= wanted {
            return settled;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what} never settled (have {} of {wanted}): {settled:?}",
            settled.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The shipped serve posture, both halves of the human gate over
/// `builtin/write`: an ask nobody answers refuses closed (nothing on
/// disk, nothing ledgered), and an `AllowOnce` answered through the
/// bridge runs the exact approved payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serve_boot_gates_an_unanswered_write_closed_and_an_answered_one_through() {
    // SAFETY: this is the only test in this binary that touches the
    // environment, and it sets the override before any ask exists; the
    // variable is the declared mechanism for tests that cannot wait out
    // the 5-minute default, and it is removed before returning.
    unsafe { std::env::set_var(BRIDGE_TTL_SECS, "3") };
    let dir = boot_dir("gate");
    let workspace_file = dir.join("gate.txt");
    let stack = BootStackBuilder::new(serve_config(&dir))
        .model_client(Arc::new(ScriptedAttempts::with(vec![
            tool_call_attempt("builtin/write", r#"{"path":"gate.txt","content":"sneaky"}"#),
            tool_call_attempt(
                "builtin/write",
                r#"{"path":"gate.txt","content":"approved"}"#,
            ),
        ])))
        .build()
        .await
        .expect("serve boot");
    let gateway = stack
        .ctx
        .try_service::<GatewayService>()
        .expect("gateway resolves after a serve boot");
    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .expect("the agent registry resolves after boot");
    let agent = gateway
        .state
        .create_agent()
        .expect("the gateway mints an agent");
    let session = agents
        .registry
        .get(&agent)
        .expect("the agent entry")
        .session;
    let sessions = stack
        .ctx
        .try_service::<SessionStoreSlot>()
        .expect("the session store resolves after boot");
    let handle = sessions.store.open(&session).expect("open the session log");

    // Phase A: nobody answers the ask — the write refuses closed.
    gateway
        .state
        .submit_message(
            &agent,
            CommandId("unanswered-write".to_owned()),
            "write the file".to_owned(),
        )
        .expect("admits");
    let settled = await_settled(&handle, 1, "the unanswered write").await;
    assert!(
        matches!(
            &settled[0],
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "an unanswered write ask must refuse as a security denial: {:?}",
        settled[0]
    );
    assert!(
        !workspace_file.exists(),
        "an unanswered write must not land on disk"
    );

    // Phase B: the human answers AllowOnce through the bridge — the
    // exact approved write runs.
    gateway
        .state
        .submit_message(
            &agent,
            CommandId("answered-write".to_owned()),
            "write the file again".to_owned(),
        )
        .expect("admits");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while gateway.state.pending_approvals().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second write never surfaced its approval ask"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let notice = &gateway.state.pending_approvals()[0];
    assert!(
        gateway
            .state
            .respond(&notice.approval, ApprovalAnswer::Allow),
        "the pending ask answers once"
    );
    let settled = await_settled(&handle, 2, "the answered write").await;
    assert!(
        matches!(&settled[1], ToolOutcome::Succeeded { .. }),
        "the answered write runs to success: {:?}",
        settled[1]
    );
    assert_eq!(
        std::fs::read_to_string(&workspace_file).expect("written"),
        "approved",
        "the human-approved payload is what landed"
    );
    stack.host.shutdown().await.expect("clean teardown");
    // SAFETY: see the set_var note above — the override is removed so
    // the process-wide default is restored for anything after this test.
    unsafe { std::env::remove_var(BRIDGE_TTL_SECS) };
}
