//! Crash-recovery regressions: what `resume` must repair beyond the
//! dangling step bracket, and what admission must refuse when a turn is
//! still open. Every test here was red on the pre-fix driver.

use std::sync::{Arc, Mutex};

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{Always, RunTool};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::llm::{
    ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelRoute, RequestMessage,
};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::{
    AgentId, AssistantSurface, DerivedSurface, SessionEventData, SessionId, SurfaceOp, TurnId,
};
use prax_contract::tool::{ToolCallId, ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model that also records every request it receives, so a
/// test can inspect what the model was actually asked (an orphan
/// `tool_use` would show up right here).
struct RecordingModel {
    responses: Mutex<Vec<Result<AssembledAttempt, LlmFailure>>>,
    requests: Arc<Mutex<Vec<LlmRequest>>>,
}

impl ModelClient for RecordingModel {
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.requests
                .lock()
                .expect("request log poisoned")
                .push(request.clone());
            let next = self.responses.lock().expect("script lock poisoned").pop();
            next.unwrap_or_else(|| Ok(text_attempt("done", FinishReason::Stop)))
        })
    }
}

fn text_attempt(text: &str, finish: FinishReason) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
        finish,
        usage: None,
        chunks: Vec::new(),
    }
}

/// The rig from `chat.rs`, over a caller-chosen sink (the fault
/// seam for append-refusal tests).
fn rig_over(
    sink: Arc<dyn EventSink>,
    model: Arc<dyn ModelClient>,
) -> (ReactDriver, Arc<SessionCore>, SessionId) {
    let sessions = Arc::new(SessionCore::new(sink));
    let session = sessions.create(None, now_millis()).expect("session").id();

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions)));
    let run = Arc::new(RunTool::new(
        Arc::new(ConcreteTerminalExecutor {
            engine: Arc::new(TerminalService::default()),
        }),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/run", Effect::Allow)],
                Effect::Deny,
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
    (driver, sessions, session)
}

fn rig(model: Arc<dyn ModelClient>) -> (ReactDriver, Arc<SessionCore>, SessionId) {
    rig_over(Arc::new(InMemorySink::new()), model)
}

/// A sink that refuses every batch carrying a line whose `event` tag is
/// the refused one — the injected store fault behind the
/// settlement-refusal test. Keyed on the tag field (not the whole line)
/// so failure text quoting the tag inside other events still commits.
struct RefusingSink {
    refuse_event_tag: &'static str,
}

impl EventSink for RefusingSink {
    fn append_lines(&self, _session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let needle = format!("\"event\":\"{}\"", self.refuse_event_tag);
        if lines.iter().any(|line| line.contains(&needle)) {
            return Err(SessionError::Persistence {
                detail: format!(
                    "injected failure: refused an append carrying event {:?}",
                    self.refuse_event_tag
                ),
            });
        }
        Ok(())
    }

    fn load_lines(&self, _session: SessionId) -> Result<Vec<String>, SessionError> {
        Ok(Vec::new())
    }
}

/// A ledgered assistant step that died mid-tool-batch: the assistant
/// message carries `tool_use`, the calls were ledgered, and NO result
/// ever settled — the exact artifact a crash between the `ToolCall` and
/// `ToolResult` appends leaves behind.
fn crash_artifact_tool_step(handle: &prax_sessions::core::SessionHandle, turn: TurnId) {
    let step = prax_contract::session::StepId(1);
    let tool_block = |id: &str| ContentBlock::ToolCall {
        id: ToolCallId(id.to_owned()),
        name: "builtin/run".to_owned(),
        arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
    };
    let ledgered_call = |id: &str| SessionEventData::ToolCall {
        turn,
        step,
        call: ToolCallId(id.to_owned()),
        name: "builtin/run".to_owned(),
        arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
    };
    handle
        .append(
            vec![
                SessionEventData::UserMessage {
                    message: RequestMessage::User {
                        content: vec![ContentBlock::Text {
                            text: "crashed mid-tool-step".to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                        source_event_seqs: vec![],
                    },
                },
                SessionEventData::TurnStart { turn },
                SessionEventData::StepStart { turn, step },
                SessionEventData::AssistantMessage {
                    turn,
                    step,
                    attempt: prax_contract::session::AttemptId(1),
                    content: vec![tool_block("call-1"), tool_block("call-2")],
                    usage: None,
                    surface: AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
                ledgered_call("call-1"),
                ledgered_call("call-2"),
            ],
            now_millis(),
        )
        .expect("crash-shaped log");
}

/// The `tool_use` ids a request's assistant history carries, and the call
/// ids its tool results answer. A provider-legal request answers every
/// use; this is the pair test 1 runs on the resumed turn's request.
fn uses_and_results(request: &LlmRequest) -> (Vec<String>, Vec<String>) {
    let mut uses = Vec::new();
    let mut results = Vec::new();
    for message in &request.messages {
        match message {
            RequestMessage::Assistant { content } => {
                for block in content {
                    if let ContentBlock::ToolCall { id, .. } = block {
                        uses.push(id.0.clone());
                    }
                }
            }
            RequestMessage::ToolResult { call, .. } => {
                results.push(call.0.clone());
            }
            _ => {}
        }
    }
    (uses, results)
}

/// HIGH (round-1): a crash mid-tool-step left a permanently dangling
/// `tool_use` — `resume` repaired only the step bracket and never
/// synthesized the missing `ToolResult`, so EVERY later model request
/// was provider-illegal. Resume must scan the open turn's ledger for
/// `ToolCall` events with no matching `ToolResult` and settle each with an
/// honest `Failed` outcome, so the very next request carries a legal
/// tool pair.
#[tokio::test]
async fn resume_settles_orphan_tool_calls_with_honest_failures() {
    let requests_log = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(text_attempt("resumed!", FinishReason::Stop))]),
        requests: Arc::clone(&requests_log),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");
    crash_artifact_tool_step(&handle, TurnId(1));

    let report = driver
        .resume(AgentId(uuid::Uuid::new_v4()), &session)
        .await
        .expect("resume completes")
        .expect("an open turn existed");
    assert_eq!(report.final_text, "resumed!", "the resumed turn finished");

    // Every ledgered ToolCall now has a ToolResult, settled honestly as
    // Failed with the crash naming.
    let events = sessions.open(&session).expect("opens").events(None);
    let mut ledgered: Vec<String> = Vec::new();
    let mut settled: Vec<String> = Vec::new();
    let mut failed_detail = None;
    for event in &events {
        match &event.data {
            SessionEventData::ToolCall { call, .. } => ledgered.push(call.0.clone()),
            SessionEventData::ToolResult {
                call,
                outcome: prax_contract::tool::ToolOutcome::Failed { error, .. },
                ..
            } => {
                settled.push(call.0.clone());
                failed_detail = Some(error.clone());
            }
            _ => {}
        }
    }
    ledgered.sort();
    settled.sort();
    assert_eq!(
        ledgered,
        vec!["call-1".to_owned(), "call-2".to_owned()],
        "the crash ledgered two calls"
    );
    assert_eq!(
        ledgered, settled,
        "every ledgered call settled after the repair"
    );
    let Some(prax_contract::error::Error::InvalidInput { detail }) = failed_detail else {
        panic!("orphans settle as Failed InvalidInput");
    };
    assert!(
        detail.0.contains("crash") && detail.0.contains("re-issue"),
        "the settlement names the crash and the remedy: {detail:?}"
    );

    // The very next model request is provider-legal: every tool_use in
    // the assistant history is answered by a tool_result message, and
    // that result reports the failure to the model.
    let requests = requests_log.lock().expect("request log poisoned");
    assert_eq!(
        requests.len(),
        1,
        "one scripted step drove the resumed turn"
    );
    let (uses, results) = uses_and_results(&requests[0]);
    let mut sorted_uses = uses.clone();
    let mut sorted_results = results.clone();
    sorted_uses.sort();
    sorted_results.sort();
    assert_eq!(
        sorted_uses,
        vec!["call-1".to_owned(), "call-2".to_owned()],
        "the history carries both tool_use blocks: {uses:?}"
    );
    assert_eq!(
        sorted_uses, sorted_results,
        "every tool_use is answered — no orphan reaches the provider: {results:?}"
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| matches!(message, RequestMessage::ToolResult { is_error: true, .. })),
        "the synthesized results reach the model as errors"
    );

    // The repaired log is fully bracketed.
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags.last().map(String::as_str),
        Some("turn/end"),
        "{tags:?}"
    );
}

/// MED (round-1): shipped entry points started turn N+1 while turn N
/// was still open after a crash (nested open brackets). `run_turn` must
/// refuse fail-closed — before admitting anything — and tell the caller
/// to resume.
#[tokio::test]
async fn run_turn_refuses_to_nest_over_an_open_turn() {
    let model: Arc<dyn ModelClient> = Arc::new(RecordingModel {
        responses: Mutex::new(Vec::new()),
        requests: Arc::new(Mutex::new(Vec::new())),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");
    handle
        .append(
            vec![
                SessionEventData::UserMessage {
                    message: RequestMessage::User {
                        content: vec![ContentBlock::Text {
                            text: "the crashed ask".to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                        source_event_seqs: vec![],
                    },
                },
                SessionEventData::TurnStart { turn: TurnId(1) },
                SessionEventData::StepStart {
                    turn: TurnId(1),
                    step: prax_contract::session::StepId(1),
                },
            ],
            now_millis(),
        )
        .expect("crash-shaped log");

    let error = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "the next ask")
        .await
        .expect_err("an open turn must refuse a new one");
    assert!(
        error.to_string().contains("is still open") && error.to_string().contains("resume"),
        "the refusal names the open turn and the remedy: {error}"
    );
    assert!(
        format!("{error:?}").contains("TurnId(1)"),
        "the refusal identifies WHICH turn is open: {error:?}"
    );

    // Nothing was admitted: the refusal precedes the user message and
    // the turn bracket, so a retried submission is never ledgered twice.
    let tags: Vec<String> = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags,
        vec![
            "user/message".to_owned(),
            "turn/start".to_owned(),
            "step/start".to_owned(),
        ],
        "the refused message admitted nothing: {tags:?}"
    );
}

/// MED x3 (round-1): the RT-6 failed-settlement append was swallowed
/// with `.ok()` at the malformed-arguments branch — if that append is
/// refused, the orphan `tool_use` the RT-6 fix exists to prevent is
/// silently recreated and the turn carries on. The refusal must close
/// the turn and surface the failure instead.
#[tokio::test]
async fn failed_settlement_append_failure_closes_the_turn() {
    // Refuse exactly the settlement appends; the brackets and messages
    // still land, mirroring a store that fails on this one commit.
    let sink = Arc::new(RefusingSink {
        refuse_event_tag: "tool/result",
    });
    let model: Arc<dyn ModelClient> = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(AssembledAttempt {
            content: vec![ContentBlock::ToolCall {
                id: ToolCallId("call-1".to_owned()),
                name: "builtin/run".to_owned(),
                arguments: "{not json".to_owned(),
            }],
            finish: FinishReason::ToolCalls,
            usage: None,
            chunks: Vec::new(),
        })]),
        requests: Arc::new(Mutex::new(Vec::new())),
    });
    let (driver, sessions, session) = rig_over(sink, model);
    let agent = AgentId(uuid::Uuid::new_v4());

    let error = driver
        .run_turn(agent, &session, "call a tool badly")
        .await
        .expect_err("a refused settlement must close the turn, not continue");
    assert!(
        error.to_string().contains("could not be ledgered"),
        "the surfaced failure names the refused settlement: {error}"
    );

    // The log closed its brackets instead of carrying on.
    let events = sessions.open(&session).expect("opens").events(None);
    let Some(prax_contract::session::SessionEventData::TurnEnd {
        reason: prax_contract::session::TurnEndReason::Error { failure },
        ..
    }) = events.last().map(|event| &event.data)
    else {
        panic!(
            "the turn must end on an error, not continue past a refused settlement: {:?}",
            events.last().map(|event| &event.data)
        );
    };
    assert!(
        failure.message.0.contains("could not be ledgered"),
        "the turn/end names the settlement refusal: {failure:?}"
    );
}
