//! The first end-to-end chat: script the model, run everything else for
//! real — permission, ledger, executor, terminal, session store.

use std::sync::{Arc, Mutex};

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{Always, RunTool};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::llm::{
    ContentBlock, FailureKind, FinishReason, LlmFailure, LlmRequest, ModelRoute, TokenUsage,
};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::SessionStore;
use prax_contract::session::{AgentId, SessionEventData, SessionId};
use prax_contract::tool::{ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{
    BackoffPolicy, DriverError, ModelClient, ReactDriver, TurnEvent, TurnReport,
};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model: pops one response per call.
struct ScriptedModel {
    responses: Mutex<Vec<Result<AssembledAttempt, LlmFailure>>>,
}

impl std::fmt::Debug for ScriptedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedModel").finish_non_exhaustive()
    }
}

impl ModelClient for ScriptedModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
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

fn tool_attempt(command: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::ToolCall {
            id: prax_contract::tool::ToolCallId("call-1".to_owned()),
            name: "builtin/run".to_owned(),
            arguments: serde_json::json!({ "command": command }).to_string(),
        }],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

fn rate_limited(retry_after_ms: u64) -> LlmFailure {
    LlmFailure {
        message: prax_contract::error::SafeString("slow down".to_owned()),
        code: prax_contract::error::ProviderFailureCode("429".to_owned()),
        kind: FailureKind::RateLimited,
        status: Some(429),
        provider_request_id: None,
        retry_after: Some(std::time::Duration::from_millis(retry_after_ms)),
    }
}

/// The full rig, minus the model: real policy/approval/ledger/terminal/
/// registry/executor/session wiring, with bash allowed.
fn rig(model: Arc<dyn ModelClient>) -> (ReactDriver, Arc<dyn SessionStore>, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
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

#[tokio::test]
async fn first_chat_bash_then_answer() {
    // The model asks bash to greet, then answers with the observed text.
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt(
                "the shell said: prax-live",
                FinishReason::Stop,
            )),
            Ok(tool_attempt("echo prax-live")),
        ]),
    });
    let cloned: Arc<ScriptedModel> = Arc::clone(&model);
    let scripted: Arc<dyn ModelClient> = cloned;
    let (driver, sessions, session) = rig(scripted);
    let agent = AgentId(uuid::Uuid::new_v4());

    let report: TurnReport = driver
        .run_turn(agent, &session, "run echo and tell me")
        .await
        .expect("turn completes");

    assert_eq!(report.steps, 2, "one tool step, one final step");
    assert_eq!(report.final_text, "the shell said: prax-live");
    // The scripted model saw the tool result in its second request.
    assert_eq!(
        model.responses.lock().expect("script").len(),
        0,
        "both calls consumed"
    );

    // The log tells the whole story in order.
    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(tags.first().map(String::as_str), Some("user/message"));
    assert_eq!(tags.get(1).map(String::as_str), Some("turn/start"));
    assert_eq!(tags.get(2).map(String::as_str), Some("step/start"));
    assert_eq!(tags.get(3).map(String::as_str), Some("assistant/message"));
    assert_eq!(tags.get(4).map(String::as_str), Some("tool/call"));
    // The tool result carries the REAL bash output.
    let tool_result = events.iter().find_map(|event| match &event.data {
        SessionEventData::ToolResult { outcome, .. } => Some(outcome.clone()),
        _ => None,
    });
    let Some(prax_contract::tool::ToolOutcome::Succeeded { content, .. }) = tool_result else {
        panic!("bash must settle succeeded");
    };
    assert!(
        format!("{content:?}").contains("prax-live"),
        "real terminal output flows back"
    );
    assert_eq!(tags.last().map(String::as_str), Some("turn/end"));
}

#[tokio::test]
async fn run_keeper_retries_rate_limits_until_success() {
    // Two 429s (with a 1ms server hint), then success.
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt("made it", FinishReason::Stop)),
            Err(rate_limited(1)),
            Err(rate_limited(1)),
        ]),
    });
    let (driver, _sessions, session) = rig(model);
    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect("keeps going through the rate limit");
    assert_eq!(report.final_text, "made it");
}

#[tokio::test]
async fn fatal_model_errors_surface_immediately() {
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![Err(LlmFailure {
            message: prax_contract::error::SafeString("no key".to_owned()),
            code: prax_contract::error::ProviderFailureCode("401".to_owned()),
            kind: FailureKind::Unauthorized,
            status: Some(401),
            provider_request_id: None,
            retry_after: None,
        })]),
    });
    let (driver, _sessions, session) = rig(model);
    let error = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect_err("401 must not be retried");
    assert!(
        matches!(error, DriverError::ModelFatal { .. }),
        "got {error:?}"
    );
}

#[tokio::test]
async fn exhausted_budget_surfaces_the_last_failure() {
    let always_limited = || rate_limited(1);
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Err(always_limited()),
            Err(always_limited()),
            Err(always_limited()),
            Err(always_limited()),
            Err(always_limited()),
        ]),
    });
    let (driver, _sessions, session) = rig(model);
    let error = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect_err("budget must run out");
    assert!(
        matches!(error, DriverError::ModelExhausted { attempts, .. } if attempts >= 4),
        "got {error:?}"
    );
}

#[tokio::test]
async fn resume_closes_a_crashed_turn_and_finishes_it() {
    // First drive: model only ever calls bash, turn hits the step cap…
    // simpler: script two tool calls then a crash-shaped stop: the turn
    // ends mid-flight by construction — we simulate the crash by pausing
    // the model after the tool step. Instead, use the step cap path: the
    // turn closes itself; the resume test needs an OPEN turn, so build
    // one by hand: run until tool step, drop the driver mid-loop is not
    // possible with the scripted seam — so craft the log directly.
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![Ok(text_attempt("resumed!", FinishReason::Stop))]),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");
    // A crashed turn: user message, turn/start, step/start, tool settled,
    // but no step/end and no turn/end.
    handle
        .append(
            vec![
                SessionEventData::UserMessage {
                    message: prax_contract::llm::RequestMessage::User {
                        content: vec![prax_contract::llm::ContentBlock::Text {
                            text: "crashed mid-step".to_owned(),
                        }],
                    },
                    surface: prax_contract::session::DerivedSurface {
                        op: prax_contract::session::SurfaceOp::Append,
                    },
                },
                SessionEventData::TurnStart {
                    turn: prax_contract::session::TurnId(1),
                },
                SessionEventData::StepStart {
                    turn: prax_contract::session::TurnId(1),
                    step: prax_contract::session::StepId(1),
                },
            ],
            now_millis(),
        )
        .expect("crash-shaped log");

    let report = driver
        .resume(AgentId(uuid::Uuid::new_v4()), &session)
        .await
        .expect("resume completes")
        .expect("an open turn existed");
    assert_eq!(report.final_text, "resumed!");
    // The repaired log is fully bracketed.
    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(tags.last().map(String::as_str), Some("turn/end"));
    let step_ends = tags.iter().filter(|tag| tag.as_str() == "step/end").count();
    assert!(step_ends >= 2, "the dangling step was closed: {tags:?}");
}

/// RED-TEAM: `block_in_place` panics on a current-thread runtime — the
/// blocking bridge called from inside one killed the caller's worker
/// outright. It is now refused with a clear error instead of panicking.
#[test]
fn run_turn_blocking_inside_a_current_thread_runtime_is_refused_not_fatal() {
    let model: Arc<dyn ModelClient> = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![]),
    });
    let (driver, _sessions, session) = rig(model);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime builds");
    let agent = AgentId(session.0);
    let result = runtime.block_on(async { driver.run_turn_blocking(agent, &session, "hi") });
    let error = result.expect_err("a current-thread runtime must refuse the blocking bridge");
    assert!(
        error.to_string().contains("current-thread runtime"),
        "names the real problem: {error}"
    );
}

// ---------- live streaming: run_turn_with_sink ----------

/// An assistant step that speaks AND calls a tool.
fn text_and_tool_attempt(text: &str, command: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![
            ContentBlock::Text {
                text: text.to_owned(),
            },
            ContentBlock::ToolCall {
                id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                name: "builtin/run".to_owned(),
                arguments: serde_json::json!({ "command": command }).to_string(),
            },
        ],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

/// The live sink sees every tool call and assistant text AS IT LANDS,
/// in landing order, and the ledger is byte-identical to the plain
/// turn's — observations never perturb the durable path. Red on old
/// code: `run_turn_with_sink` did not exist.
#[tokio::test]
async fn run_turn_with_sink_streams_events_in_landing_order() {
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt(
                "the shell said: prax-live",
                FinishReason::Stop,
            )),
            Ok(text_and_tool_attempt("chạy trước", "echo prax-live")),
        ]),
    });
    let (driver, sessions, session) = rig(model);
    let agent = AgentId(uuid::Uuid::new_v4());

    let events = Mutex::new(Vec::new());
    let report = driver
        .run_turn_with_sink(agent, &session, "run echo", &mut |event| {
            events.lock().expect("sink lock").push(event);
        })
        .await
        .expect("turn completes");

    assert_eq!(report.steps, 2, "one tool step, one final step");
    assert_eq!(report.final_text, "the shell said: prax-live");

    // Landing order: mid-turn text, the tool call, the settled result,
    // the final text, settled. The tool call arrives BEFORE the turn is
    // over, its result right after execution.
    let events = events.into_inner().expect("sink lock");
    assert_eq!(events.len(), 5, "every landing observed once: {events:?}");
    assert!(
        matches!(&events[0], TurnEvent::AssistantText { text } if text.as_str() == "chạy trước"),
        "the text spoken alongside the call streams first: {events:?}"
    );
    assert!(
        matches!(&events[1], TurnEvent::ToolCall { name, summary }
            if name.as_str() == "builtin/run" && summary.contains("echo")),
        "the tool call lands with an argument summary: {events:?}"
    );
    assert!(
        matches!(&events[2], TurnEvent::ToolResult { call, body_tail }
            if call.0.as_str() == "call-1" && body_tail.contains("prax-live")),
        "the executed result lands with its output tail: {events:?}"
    );
    assert!(
        matches!(&events[3], TurnEvent::AssistantText { text }
            if text.as_str() == "the shell said: prax-live"),
        "the final answer streams when its message lands: {events:?}"
    );
    assert!(
        matches!(events[4], TurnEvent::Settled),
        "settled last: {events:?}"
    );

    // The ledger is unchanged: the same bracketed story the plain
    // `run_turn` writes (chat parity holds under streaming).
    let tags: Vec<String> = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(tags.first().map(String::as_str), Some("user/message"));
    assert_eq!(tags.last().map(String::as_str), Some("turn/end"));
    assert_eq!(
        tags.iter()
            .filter(|tag| tag.as_str() == "assistant/message")
            .count(),
        2,
        "both assistant messages committed exactly as before: {tags:?}"
    );
    assert_eq!(
        tags.iter()
            .filter(|tag| tag.as_str() == "tool/call")
            .count(),
        1,
        "the tool call ledgered once: {tags:?}"
    );
    assert_eq!(
        tags.iter()
            .filter(|tag| tag.as_str() == "tool/result")
            .count(),
        1,
        "the tool settled once: {tags:?}"
    );
}

/// A turn that dies on a fatal model error ends on that error — the
/// sink never sees a `Settled` (and nothing else: nothing landed).
#[tokio::test]
async fn sink_gets_no_settled_event_when_the_model_dies() {
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![Err(LlmFailure {
            message: prax_contract::error::SafeString("no key".to_owned()),
            code: prax_contract::error::ProviderFailureCode("401".to_owned()),
            kind: FailureKind::Unauthorized,
            status: Some(401),
            provider_request_id: None,
            retry_after: None,
        })]),
    });
    let (driver, _sessions, session) = rig(model);
    let events = Mutex::new(Vec::new());
    let error = driver
        .run_turn_with_sink(
            AgentId(uuid::Uuid::new_v4()),
            &session,
            "hi",
            &mut |event| {
                events.lock().expect("sink lock").push(event);
            },
        )
        .await
        .expect_err("401 must not be retried");
    assert!(
        matches!(error, DriverError::ModelFatal { .. }),
        "got {error:?}"
    );
    let events = events.into_inner().expect("sink lock");
    assert!(
        events.is_empty(),
        "a failed turn emits nothing, Settled included: {events:?}"
    );
}

// ---------- the settled report carries the turn's token usage ----------

/// The settled report sums the attempts' usage over the whole turn:
/// prompt and completion add up across the tool step and the final
/// answer, and an optional field stays `None` only while no attempt
/// ever reported it. Red on the old code: the report carried no usage
/// at all.
#[tokio::test]
async fn the_settled_report_sums_the_attempts_usage() {
    let mut tool_step = tool_attempt("echo usage");
    tool_step.usage = Some(TokenUsage {
        input: 100,
        output: 20,
        cache_read: Some(30),
        cache_write: None,
        reasoning: Some(5),
    });
    let mut final_step = text_attempt("answer", FinishReason::Stop);
    final_step.usage = Some(TokenUsage {
        input: 50,
        output: 10,
        cache_read: None,
        cache_write: Some(7),
        reasoning: None,
    });
    let (driver, _sessions, session) = rig(Arc::new(ScriptedModel {
        // The script pops from the BACK: the tool step plays first.
        responses: Mutex::new(vec![Ok(final_step), Ok(tool_step)]),
    }));

    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "run and answer")
        .await
        .expect("turn completes");

    assert_eq!(
        report.usage,
        Some(TokenUsage {
            input: 150,
            output: 30,
            cache_read: Some(30),
            cache_write: Some(7),
            reasoning: Some(5),
        }),
        "prompt and completion sum over both attempts; optional fields \
         sum where reported and stay None only when never reported"
    );
}

/// A provider that reports no usage settles a usage-less report:
/// `None`, not a zeroed usage (a zero would fabricate a measurement
/// the provider never sent).
#[tokio::test]
async fn a_turn_without_reported_usage_settles_none() {
    let (driver, _sessions, session) = rig(Arc::new(ScriptedModel {
        responses: Mutex::new(vec![Ok(text_attempt("done", FinishReason::Stop))]),
    }));

    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect("turn completes");

    assert_eq!(
        report.usage, None,
        "no reported usage stays None, never zero"
    );
}

// ---------- retry coverage: server errors and transport closes ----------

/// A 5xx-shaped failure, normalized as `Other` (or a transport that
/// closed mid-stream): transient server trouble the run-keeper may
/// legitimately retry.
fn server_error(kind: FailureKind, status: u16) -> LlmFailure {
    LlmFailure {
        message: prax_contract::error::SafeString("upstream broke".to_owned()),
        code: prax_contract::error::ProviderFailureCode(status.to_string()),
        kind,
        status: Some(status),
        provider_request_id: None,
        retry_after: None,
    }
}

/// Server errors are transient: two 500s then a recovery — the turn
/// rides them out and completes. The asymmetry with rate limits is the
/// BUDGET, not the right to retry. Red on the old code: `Other` was
/// fatal, so the first 500 killed the turn.
#[tokio::test]
async fn server_errors_are_retried_and_the_turn_completes() {
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt("recovered", FinishReason::Stop)),
            Err(server_error(FailureKind::Other, 500)),
            Err(server_error(FailureKind::Other, 500)),
        ]),
    });
    let scripted: Arc<dyn ModelClient> = Arc::<ScriptedModel>::clone(&model);
    let (driver, _sessions, session) = rig(scripted);
    let report = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect("the turn rides out two 500s");
    assert_eq!(report.final_text, "recovered");
    assert_eq!(
        model.responses.lock().expect("script").len(),
        0,
        "both failed attempts and the success were consumed"
    );
}

/// A persistent transport death exhausts after EXACTLY 3 attempts —
/// tighter than the rate-limit budget (the rig's `max_attempts` is 5,
/// so exhaustion at 3 proves the tighter budget governs) and not a
/// one-strike fatality either. Red on the old code: the first failure
/// surfaced as `ModelFatal` with no retry at all.
#[tokio::test]
async fn a_persistent_transport_failure_exhausts_the_tighter_budget() {
    let broken = || server_error(FailureKind::TransportClosed, 503);
    let model = Arc::new(ScriptedModel {
        responses: Mutex::new(vec![Err(broken()), Err(broken()), Err(broken())]),
    });
    let (driver, _sessions, session) = rig(model);
    let error = driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &session, "hi")
        .await
        .expect_err("a persistent failure must exhaust");
    assert!(
        matches!(error, DriverError::ModelExhausted { attempts: 3, .. }),
        "exactly the tighter 3-attempt budget was spent: {error:?}"
    );
}

// ---------- D2: the executed tool result streams too ----------

fn ledger_tags(sessions: &Arc<dyn SessionStore>, session: &SessionId) -> Vec<String> {
    sessions
        .open(session)
        .expect("opens")
        .events(None)
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect()
}

/// D2: the live sink carries the executed tool result — `ToolCall`
/// streams BEFORE execution, `ToolResult` AFTER the result's ledger
/// append, both before `Settled` — and the stream leaves the ledger
/// byte-identical to the plain turn's (observations never perturb the
/// durable path). Red on old code: the driver streamed no tool result,
/// so a UI could not settle the tool block's output mid-turn.
#[tokio::test]
async fn sink_streams_tool_result_after_execution_before_settled() {
    // The plain turn defines the ledger truth the stream must not bend.
    let (plain_driver, plain_sessions, plain_session) = rig(Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt(
                "the shell said: prax-live",
                FinishReason::Stop,
            )),
            Ok(text_and_tool_attempt("chạy trước", "echo prax-live")),
        ]),
    }));
    let plain = plain_driver
        .run_turn(AgentId(uuid::Uuid::new_v4()), &plain_session, "run echo")
        .await
        .expect("plain turn completes");

    // Same script, streamed: same turn, plus the live observations.
    let (driver, sessions, session) = rig(Arc::new(ScriptedModel {
        responses: Mutex::new(vec![
            Ok(text_attempt(
                "the shell said: prax-live",
                FinishReason::Stop,
            )),
            Ok(text_and_tool_attempt("chạy trước", "echo prax-live")),
        ]),
    }));
    let events = Mutex::new(Vec::new());
    let streamed = driver
        .run_turn_with_sink(
            AgentId(uuid::Uuid::new_v4()),
            &session,
            "run echo",
            &mut |event| {
                events.lock().expect("sink lock").push(event);
            },
        )
        .await
        .expect("streamed turn completes");
    assert_eq!(plain.steps, streamed.steps, "same turn shape");
    assert_eq!(plain.final_text, streamed.final_text, "same answer");

    // Call BEFORE result, both BEFORE settled; the tail carries the
    // real terminal output.
    let events = events.into_inner().expect("sink lock");
    let call_at = events
        .iter()
        .position(|event| {
            matches!(event, TurnEvent::ToolCall { name, .. } if name.as_str() == "builtin/run")
        })
        .expect("the tool call streamed");
    let result_at = events
        .iter()
        .position(|event| {
            matches!(event, TurnEvent::ToolResult { call, body_tail }
                if call.0.as_str() == "call-1" && body_tail.contains("prax-live"))
        })
        .expect("the executed result streamed with its output tail");
    let settled_at = events
        .iter()
        .position(|event| matches!(event, TurnEvent::Settled))
        .expect("the turn settled");
    assert!(
        call_at < result_at,
        "the call streams before execution: {events:?}"
    );
    assert!(
        result_at < settled_at,
        "the result streams before settled: {events:?}"
    );

    // Ledger parity, event for event, against the plain turn.
    assert_eq!(
        ledger_tags(&sessions, &session),
        ledger_tags(&plain_sessions, &plain_session),
        "streaming must not perturb the ledger"
    );
}
