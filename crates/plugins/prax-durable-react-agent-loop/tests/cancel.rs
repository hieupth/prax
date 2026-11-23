//! Cancel round-trip (CC-F-08 server side, CC-B-13): a slow scripted
//! model holds a turn mid-stream, `cancel_turn` flips the token, and the
//! drive loop — not the cancel caller — settles the log with
//! `turn/end{reason:interrupted}` and closed brackets.

use std::sync::{Arc, Mutex};

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{Always, RunTool};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::llm::{ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelRoute};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::SessionStore;
use prax_contract::session::{AgentId, SessionEventData, SessionId, TurnEndReason};
use prax_contract::tool::{ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_permission_policy::PermissionPolicyService;
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A model that streams one fragment, then holds the stream open until
/// the turn is cancelled (a real provider stall — tokens arrive, then
/// nothing). The oneshot tells the test the fragment is out.
struct MidStreamStall {
    streamed: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl std::fmt::Debug for MidStreamStall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MidStreamStall").finish_non_exhaustive()
    }
}

impl ModelClient for MidStreamStall {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        unreachable!("complete_with is the path under test")
    }

    fn complete_with<'a>(
        &'a self,
        _request: &'a LlmRequest,
        on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            on_chunk(&prax_contract::llm::LlmChunk::TextDelta {
                index: 0,
                fragment: "partial".to_owned(),
            });
            if let Some(signal) = self
                .streamed
                .lock()
                .expect("stream signal lock poisoned")
                .take()
            {
                let _ = signal.send(());
            }
            // The stall the cancel must cut through; when the drive
            // loop drops this future the timer never fires.
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            unreachable!("the stall is dropped before completing");
        })
    }
}

/// The full rig from `chat.rs`, minus the model. The driver is `Arc`
/// so the turn can run on a spawned task while the test cancels.
fn rig(model: Arc<dyn ModelClient>) -> (Arc<ReactDriver>, Arc<dyn SessionStore>, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions)));
    let run = Arc::new(RunTool::new(
        Arc::new(ConcreteTerminalExecutor {
            engine: Arc::new(TerminalService::default()),
        }),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(prax_permission_policy::policy::Policy::from_rules(
                vec![prax_permission_policy::policy::Rule::exact(
                    "builtin/run",
                    prax_permission_policy::policy::Effect::Allow,
                )],
                prax_permission_policy::policy::Effect::Deny,
            )),
        }),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::clone(&checkpoint),
    ));
    run.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let run_impl: Arc<dyn prax_tools::registry::ToolImpl> = run;
    registry.register(run_impl).expect("run registers");

    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = ReactDriver::new(
        Arc::clone(&sessions),
        registry,
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "scripted".to_owned(),
            model: "scripted".to_owned(),
        },
        BackoffPolicy {
            base: std::time::Duration::from_millis(1),
            ceiling: std::time::Duration::from_millis(5),
            max_attempts: 5,
        },
    );
    (Arc::new(driver), sessions, session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_stream_cancel_settles_interrupted_with_closed_brackets() {
    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
    let model = Arc::new(MidStreamStall {
        streamed: Mutex::new(Some(signal_tx)),
    });
    let cloned: Arc<MidStreamStall> = Arc::clone(&model);
    let scripted: Arc<dyn ModelClient> = cloned;
    let (driver, sessions, session) = rig(scripted);
    let agent = AgentId(uuid::Uuid::new_v4());

    let turn_task = tokio::spawn({
        let driver = Arc::clone(&driver);
        let session = session.clone();
        let agent = agent.clone();
        async move { driver.run_turn(agent, &session, "say something slow").await }
    });

    // Wait until the fragment actually streamed, THEN cancel — the
    // stall future is what the select drops.
    signal_rx.await.expect("the model streamed its fragment");
    assert!(
        driver.cancel_turn(&agent),
        "an in-flight turn reports a real cancel"
    );

    let report = turn_task
        .await
        .expect("turn task joins")
        .expect("a cancelled turn is a SETTLE, not an error");
    assert_eq!(report.final_text, "", "nothing settles that never finished");

    // The log closes every bracket and names the honest reason.
    let handle = sessions.open(&session).expect("opens");
    let events = handle.events(None);
    assert_eq!(
        events.last().map(|event| &event.data),
        Some(&SessionEventData::TurnEnd {
            turn: prax_contract::session::TurnId(1),
            reason: TurnEndReason::Interrupted,
        }),
        "the last committed fact is the interrupted turn/end"
    );
    let mut open_steps = 0_usize;
    for event in &events {
        match &event.data {
            SessionEventData::StepStart { .. } => open_steps += 1,
            SessionEventData::StepEnd { .. } => open_steps = open_steps.saturating_sub(1),
            _ => {}
        }
    }
    assert_eq!(
        open_steps, 0,
        "no dangling step/start: the interrupt closed it"
    );
    // The stalled attempt is recorded as an attempt, never as history.
    assert!(
        events
            .iter()
            .any(|event| matches!(event.data, SessionEventData::AssistantAttempt { .. })),
        "the partial attempt is ledgered as assistant/attempt"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.data, SessionEventData::AssistantMessage { .. })),
        "a cancelled stream never commits assistant/message"
    );
}

/// Cancelling with no turn running is an honest `false` — the answer
/// must mean "a turn was interrupted", not "we pressed a button".
#[tokio::test]
async fn cancel_without_a_running_turn_is_false() {
    let model: Arc<dyn ModelClient> = Arc::new(ScriptedIdle);
    let (driver, _sessions, session) = rig(model);
    let agent = AgentId(uuid::Uuid::new_v4());
    assert!(!driver.cancel_turn(&agent), "nothing in flight");
    // And after a completed turn the registry is empty again.
    let _ = driver
        .run_turn(agent.clone(), &session, "hi")
        .await
        .expect("turn completes");
    assert!(
        !driver.cancel_turn(&agent),
        "the finished turn deregistered"
    );
}

/// Answers instantly with one fixed completion.
struct ScriptedIdle;

impl ModelClient for ScriptedIdle {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "done".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }

    fn complete_with<'a>(
        &'a self,
        request: &'a LlmRequest,
        _on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        self.complete(request)
    }
}
