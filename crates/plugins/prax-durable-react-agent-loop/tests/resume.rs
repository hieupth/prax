//! Crash-recovery regressions: what `resume` must repair beyond the
//! dangling step bracket, and what admission must refuse when a turn is
//! still open. Every test here was red on the pre-fix driver, except
//! the explicit guard (`speak_half_still_says_interrupted_before_
//! execution`), which pins wording that must NOT change.

use std::sync::{Arc, Mutex};

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{Always, RunTool};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::auth::PrincipalId;
use prax_contract::error::PolicyRef;
use prax_contract::llm::{
    ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelRoute, RequestMessage,
};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::{
    AgentId, AssistantSurface, DerivedSurface, OperationEvent, OperationId, SessionEventData,
    SessionId, SessionStore, StepId, SurfaceOp, TurnId,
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
) -> (ReactDriver, Arc<dyn SessionStore>, SessionId) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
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

fn rig(model: Arc<dyn ModelClient>) -> (ReactDriver, Arc<dyn SessionStore>, SessionId) {
    rig_over(Arc::new(InMemorySink::new()), model)
}

/// A sink that refuses every batch carrying a line whose `event` tag is
/// the refused one — the injected store fault behind the
/// settlement-refusal test. Keyed on the tag field (not the whole line)
/// so failure text quoting the tag inside other events still commits.
/// Like a real backend, it DURABLY tracks every accepted line and serves
/// them back — the store's tail check validates against the durable end.
struct RefusingSink {
    refuse_event_tag: &'static str,
    accepted: Mutex<Vec<String>>,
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
        self.accepted
            .lock()
            .expect("accepted log poisoned")
            .extend(lines.iter().cloned());
        Ok(())
    }

    fn load_lines(&self, _session: SessionId) -> Result<Vec<String>, SessionError> {
        Ok(self.accepted.lock().expect("accepted log poisoned").clone())
    }
}

/// The transient store fault behind the execute-half death test: refuse
/// the first `budget` appends carrying the refused event tag, then
/// recover — the in-process death happens against the failing store,
/// while the later crash-repair lands after it recovers. Accepted lines
/// are durably tracked (see `RefusingSink`).
struct TransientRefusingSink {
    refuse_event_tag: &'static str,
    remaining: Mutex<usize>,
    accepted: Mutex<Vec<String>>,
}

impl EventSink for TransientRefusingSink {
    fn append_lines(&self, _session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        let needle = format!("\"event\":\"{}\"", self.refuse_event_tag);
        if lines.iter().any(|line| line.contains(&needle)) {
            let mut remaining = self.remaining.lock().expect("fault budget poisoned");
            if *remaining > 0 {
                *remaining -= 1;
                drop(remaining);
                return Err(SessionError::Persistence {
                    detail: format!(
                        "injected failure: refused an append carrying event {:?}",
                        self.refuse_event_tag
                    ),
                });
            }
        }
        self.accepted
            .lock()
            .expect("accepted log poisoned")
            .extend(lines.iter().cloned());
        Ok(())
    }

    fn load_lines(&self, _session: SessionId) -> Result<Vec<String>, SessionError> {
        Ok(self.accepted.lock().expect("accepted log poisoned").clone())
    }
}

/// A ledgered assistant step that died mid-tool-batch: the assistant
/// message carries `tool_use`, the calls were ledgered, and NO result
/// ever settled — the exact artifact a crash between the `ToolCall` and
/// `ToolResult` appends leaves behind.
fn crash_artifact_tool_step(handle: &prax_contract::session::SessionHandle, turn: TurnId) {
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

/// HIGH (round-2): `speak_and_ledger_calls` used to commit the
/// assistant message and each `ToolCall` in SEPARATE appends — a crash
/// in between left a `tool_use` whose `ToolCall` event never landed.
/// The turn-scoped ToolCall-vs-ToolResult scan cannot see such an
/// orphan, so the history stayed permanently provider-illegal. Resume
/// must diff the assistant messages' `tool_use` ids against the ledgered
/// calls/results and synthesize the same honest settlement for the
/// never-ledgered ids, so the very next request is provider-legal.
#[tokio::test]
async fn resume_synthesizes_settlements_for_never_ledgered_tool_uses() {
    let requests_log = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(text_attempt("resumed!", FinishReason::Stop))]),
        requests: Arc::clone(&requests_log),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");
    never_ledgered_artifact(&handle, TurnId(1));

    let report = driver
        .resume(AgentId(uuid::Uuid::new_v4()), &session)
        .await
        .expect("resume completes")
        .expect("an open turn existed");
    assert_eq!(report.final_text, "resumed!", "the resumed turn finished");

    // The never-ledgered tool_use got an honest settlement even though
    // no ToolCall event ever existed for it.
    let events = sessions.open(&session).expect("opens").events(None);
    let mut settled_calls: Vec<String> = Vec::new();
    let mut never_ledgered_settlement: Option<String> = None;
    for event in &events {
        if let SessionEventData::ToolResult {
            call,
            outcome: prax_contract::tool::ToolOutcome::Failed { error, content },
            ..
        } = &event.data
        {
            settled_calls.push(call.0.clone());
            if call.0 == "call-9" {
                let prax_contract::error::Error::InvalidInput { detail } = error else {
                    panic!(
                        "no dispatch evidence, so the settlement stays interrupted-text: {error:?}"
                    );
                };
                assert!(
                    detail.0.contains("before execution") && detail.0.contains("re-issue"),
                    "no dispatch evidence means interrupted-before-execution: {detail:?}"
                );
                assert!(
                    !detail.0.contains("landed"),
                    "the no-evidence case must not claim the effect landed: {detail:?}"
                );
                never_ledgered_settlement = Some(text_blocks(content));
            }
        }
    }
    assert_eq!(
        settled_calls,
        vec!["call-9".to_owned()],
        "the never-ledgered tool_use settled exactly once: {settled_calls:?}"
    );
    assert!(
        never_ledgered_settlement
            .as_deref()
            .is_some_and(|text| text.contains("before it executed")),
        "the settlement tells the model the call never ran: {never_ledgered_settlement:?}"
    );

    // The very next model request is provider-legal: the orphan tool_use
    // from the message is answered by the synthesized result.
    let requests = requests_log.lock().expect("request log poisoned");
    assert_eq!(
        requests.len(),
        1,
        "one scripted step drove the resumed turn"
    );
    let (uses, results) = uses_and_results(&requests[0]);
    assert_eq!(
        uses,
        vec!["call-9".to_owned()],
        "the history carries the message's tool_use: {uses:?}"
    );
    assert_eq!(
        uses, results,
        "every tool_use is answered — no orphan reaches the provider: {results:?}"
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

/// HIGH (round-2), phase A: an EXECUTE-half settlement refusal — the
/// result append AFTER dispatch — used to propagate with `?` and leave
/// the turn OPEN; the later `TurnOpen` self-heal then wrote a FALSE
/// "crash before it executed" over tools whose effects HAD landed. The
/// refusal must route through the same close-turn path as the speak
/// half: brackets closed, turn ended on an error naming the refused
/// settlement. Phase B proves the crash-shaped sibling of the same
/// death (dispatch markers committed, process died before the result
/// append) settles CASE-HONEST on resume: evidence of dispatch says
/// "treat the effect as landed and reconcile", never "before
/// execution".
#[tokio::test]
async fn execute_half_settlement_death_closes_the_turn_and_resume_says_effects_may_have_landed() {
    // The store refuses exactly ONE result append — the injected fault
    // behind the execute-half settlement death — then recovers, so the
    // crash-repair in phase B can land.
    let sink = Arc::new(TransientRefusingSink {
        refuse_event_tag: "tool/result",
        remaining: Mutex::new(1),
        accepted: Mutex::new(Vec::new()),
    });
    let model: Arc<dyn ModelClient> = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(AssembledAttempt {
            content: vec![ContentBlock::ToolCall {
                id: ToolCallId("call-1".to_owned()),
                name: "builtin/run".to_owned(),
                arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
            }],
            finish: FinishReason::ToolCalls,
            usage: None,
            chunks: Vec::new(),
        })]),
        requests: Arc::new(Mutex::new(Vec::new())),
    });
    let (driver, sessions, session) = rig_over(sink, model);
    let agent = AgentId(uuid::Uuid::new_v4());

    // Phase A: the executor dispatched (the checkpoint ledger holds the
    // intent and dispatch markers below) and the result append was
    // refused — the death must CLOSE the turn, then surface.
    let error = driver
        .run_turn(agent.clone(), &session, "run echo through the executor")
        .await
        .expect_err("a refused execute-half settlement must close the turn, not continue");
    assert!(
        error.to_string().contains("could not be ledgered") && error.to_string().contains("call-1"),
        "the surfaced failure names the refused settlement and the call: {error}"
    );

    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert!(
        tags.contains(&"operation/dispatched".to_owned()),
        "the effects really dispatched before the death: {tags:?}"
    );
    assert_eq!(
        tags.last().map(String::as_str),
        Some("turn/end"),
        "the execute-half death closed the turn: {tags:?}"
    );
    let Some(SessionEventData::TurnEnd {
        reason: prax_contract::session::TurnEndReason::Error { failure },
        ..
    }) = events.last().map(|event| &event.data)
    else {
        panic!("the turn must end on an error: {tags:?}");
    };
    assert!(
        failure.message.0.contains("could not be ledgered"),
        "the turn/end names the execute-half refusal: {failure:?}"
    );

    // Phase B: the crash-shaped sibling of the same death — the call was
    // ledgered, the effect dispatched, and the process died before any
    // result append, leaving the turn open. Resume must settle the
    // orphan by its evidence: dispatched, so "may have landed".
    let handle = sessions.open(&session).expect("opens");
    ledgered_orphan_turn(&handle, TurnId(2), "the second ask", "call-x", "echo again");
    let dispatched_operation = dispatch_operation(&handle);

    driver
        .resume(agent, &session)
        .await
        .expect("resume completes")
        .expect("the open turn resumed");

    let events = sessions.open(&session).expect("opens").events(None);
    let settled = events.iter().find_map(|event| match &event.data {
        SessionEventData::ToolResult {
            call,
            outcome: prax_contract::tool::ToolOutcome::Failed { error, content },
            ..
        } if call.0 == "call-x" => Some((error, content)),
        _ => None,
    });
    let Some((error, content)) = settled else {
        panic!(
            "the dispatched orphan must settle on resume: {:?}",
            events
                .iter()
                .map(|event| prax_contract::wire::tag_of(&event.data))
                .collect::<Vec<_>>()
        );
    };
    let prax_contract::error::Error::UnknownEffect { operation, .. } = error else {
        panic!("dispatch evidence settles as effect-uncertain, not invalid-input: {error:?}");
    };
    assert_eq!(
        operation, &dispatched_operation,
        "the settlement points at the dispatched operation"
    );
    let text = text_blocks(content);
    assert!(
        text.contains("landed") && text.contains("reconcile"),
        "the settlement says the effect may have landed and to reconcile: {text:?}"
    );
    assert!(
        !text.contains("before it executed"),
        "a dispatched orphan must never read as interrupted-before-execution: {text:?}"
    );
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
        accepted: Mutex::new(Vec::new()),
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

/// A never-ledgered `tool_use`: the assistant message carrying
/// `tool_use` call-9 committed, and the crash landed BEFORE its
/// `ToolCall` event — the exact artifact the old per-call speak appends
/// (message first, then each call separately) left behind when the
/// process died between them.
fn never_ledgered_artifact(handle: &prax_contract::session::SessionHandle, turn: TurnId) {
    let step = StepId(1);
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
                    },
                },
                SessionEventData::TurnStart { turn },
                SessionEventData::StepStart { turn, step },
                SessionEventData::AssistantMessage {
                    turn,
                    step,
                    attempt: prax_contract::session::AttemptId(1),
                    content: vec![ContentBlock::ToolCall {
                        id: ToolCallId("call-9".to_owned()),
                        name: "builtin/run".to_owned(),
                        arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
                    }],
                    usage: None,
                    surface: AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
            ],
            now_millis(),
        )
        .expect("never-ledgered crash-shaped log");
}

/// Guard (round-2): with dispatch evidence BELOW the orphan's anchor —
/// an operation dispatched by an EARLIER, fully settled turn — the
/// orphan must still settle as interrupted-before-execution. The
/// evidence scan anchors per call; a stale marker from a previous turn
/// must never flip the story into "the effect may have landed".
#[tokio::test]
async fn speak_half_still_says_interrupted_before_execution() {
    let requests_log = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(text_attempt("resumed!", FinishReason::Stop))]),
        requests: Arc::clone(&requests_log),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");

    // Turn 1 ran a dispatched effect and closed cleanly — its dispatch
    // marker stays in the ledger forever, at a seq below turn 2's
    // orphan.
    settled_dispatched_turn(&handle, TurnId(1), "call-old", "echo old");
    // Turn 2 is the speak-half crash shape: the call was LEDGERED (the
    // assistant message and its ToolCall landed), the process died
    // before any dispatch, no result — an open turn.
    ledgered_orphan_turn(
        &handle,
        TurnId(2),
        "the crashed ask",
        "call-new",
        "echo new",
    );

    driver
        .resume(AgentId(uuid::Uuid::new_v4()), &session)
        .await
        .expect("resume completes")
        .expect("the open turn resumed");

    let events = sessions.open(&session).expect("opens").events(None);
    let settled = events.iter().find_map(|event| match &event.data {
        SessionEventData::ToolResult {
            call,
            outcome: prax_contract::tool::ToolOutcome::Failed { error, content },
            ..
        } if call.0 == "call-new" => Some((error, content)),
        _ => None,
    });
    let Some((error, content)) = settled else {
        panic!("the ledgered speak-half orphan must settle on resume");
    };
    let prax_contract::error::Error::InvalidInput { detail } = error else {
        panic!(
            "a stale earlier-turn dispatch marker must not change the settlement kind: {error:?}"
        );
    };
    assert!(
        detail.0.contains("before execution") && detail.0.contains("re-issue"),
        "no evidence after the anchor keeps the interrupted text: {detail:?}"
    );
    let text = text_blocks(content);
    assert!(
        text.contains("before it executed"),
        "the model is told the call never ran: {text:?}"
    );
    assert!(
        !text.contains("landed") && !text.contains("reconcile"),
        "the no-evidence case must not borrow the evidence wording: {text:?}"
    );
}

/// HIGH (round-3, a1): a CHILD effect — a `task` delegation — landed
/// while its parent-side settlement died. The durable trace is the
/// `subagent/activated` (and `subagent/settled`) lineage records in the
/// PARENT's log, committed after the orphaned call was ledgered; there
/// is no `operation/dispatched` marker, because a delegation is not an
/// external-effect dispatch. The orphan scan must consult that child
/// evidence and settle the orphan as "treat as landed and reconcile" —
/// the false "interrupted before it executed" story would invite the
/// model to re-issue the delegation and run the child a second time.
#[tokio::test]
async fn resume_says_may_have_landed_over_child_effect_evidence() {
    let requests_log = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(vec![Ok(text_attempt("resumed!", FinishReason::Stop))]),
        requests: Arc::clone(&requests_log),
    });
    let (driver, sessions, session) = rig(model);
    let handle = sessions.open(&session).expect("opens");

    // The crash shape: the `task` call was ledgered, the child RAN and
    // settled (its lineage records committed in the parent's log), and
    // the parent died before the `task` result settled. The turn is
    // still open.
    let turn = TurnId(1);
    let step = StepId(1);
    handle
        .append(
            vec![
                SessionEventData::UserMessage {
                    message: RequestMessage::User {
                        content: vec![ContentBlock::Text {
                            text: "delegate the subtask".to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::TurnStart { turn },
                SessionEventData::StepStart { turn, step },
                SessionEventData::AssistantMessage {
                    turn,
                    step,
                    attempt: prax_contract::session::AttemptId(1),
                    content: vec![ContentBlock::ToolCall {
                        id: ToolCallId("call-task".to_owned()),
                        name: "task".to_owned(),
                        arguments: serde_json::json!({ "task": "the subtask" }).to_string(),
                    }],
                    usage: None,
                    surface: AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::ToolCall {
                    turn,
                    step,
                    call: ToolCallId("call-task".to_owned()),
                    name: "task".to_owned(),
                    arguments: serde_json::json!({ "task": "the subtask" }).to_string(),
                },
                // The child actually ran: durable lineage in the parent's
                // log, exactly what the subagent manager commits.
                SessionEventData::Subagent(prax_contract::session::SubagentEvent::Activated {
                    activation: prax_contract::orchestration::ActivationId(uuid::Uuid::new_v4()),
                    parent: AgentId(uuid::Uuid::new_v4()),
                    child: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                }),
                SessionEventData::Subagent(prax_contract::session::SubagentEvent::Settled {
                    activation: prax_contract::orchestration::ActivationId(uuid::Uuid::new_v4()),
                    stop: prax_contract::orchestration::SubagentStop::Completed,
                }),
            ],
            now_millis(),
        )
        .expect("child-effect crash-shaped log");

    driver
        .resume(AgentId(uuid::Uuid::new_v4()), &session)
        .await
        .expect("resume completes")
        .expect("the open turn resumed");

    let events = sessions.open(&session).expect("opens").events(None);
    let settled = events.iter().find_map(|event| match &event.data {
        SessionEventData::ToolResult {
            call,
            outcome: prax_contract::tool::ToolOutcome::Failed { error, content },
            ..
        } if call.0 == "call-task" => Some((error, content)),
        _ => None,
    });
    let Some((error, content)) = settled else {
        panic!("the child-effect orphan must settle on resume");
    };
    let text = text_blocks(content);
    assert!(
        text.contains("landed") && text.contains("reconcile"),
        "child evidence must settle the landed-and-reconcile story: {text:?}"
    );
    assert!(
        !text.contains("before it executed"),
        "a landed child must never read as interrupted-before-execution: {text:?}"
    );
    assert!(
        !matches!(
            error,
            prax_contract::error::Error::InvalidInput { detail: _ }
        ),
        "the no-evidence error kind must not be used over child evidence: {error:?}"
    );
}

/// HIGH (round-3, a2): after an EXECUTE-half settlement death the turn is
/// CLOSED with its `tool_use` unanswered. Old behavior stranded the
/// orphan forever: `resume` is open-turn-gated and the next `run_turn`
/// drove a provider-illegal request. The repair must settle the most
/// recent turn's orphans regardless of open/closed — the next turn's
/// first request then answers every `tool_use` — and the surfaced
/// diagnostic must state what actually happened, not claim closing
/// "avoids" the orphan.
#[tokio::test]
async fn a_closed_death_turns_orphan_settles_before_the_next_turn() {
    // The store refuses exactly one result append — the execute-half
    // settlement death — then recovers, so the next turn can repair.
    let sink = Arc::new(TransientRefusingSink {
        refuse_event_tag: "tool/result",
        remaining: Mutex::new(1),
        accepted: Mutex::new(Vec::new()),
    });
    let requests_log = Arc::new(Mutex::new(Vec::new()));
    // `RecordingModel` pops from the END, so the follow-up answer sits
    // first and the tool-call attempt second.
    let model = Arc::new(RecordingModel {
        responses: Mutex::new(vec![
            Ok(text_attempt("follow-up done", FinishReason::Stop)),
            Ok(AssembledAttempt {
                content: vec![ContentBlock::ToolCall {
                    id: ToolCallId("call-1".to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
                }],
                finish: FinishReason::ToolCalls,
                usage: None,
                chunks: Vec::new(),
            }),
        ]),
        requests: Arc::clone(&requests_log),
    });
    let (driver, sessions, session) = rig_over(sink, model);
    let agent = AgentId(uuid::Uuid::new_v4());

    let error = driver
        .run_turn(agent.clone(), &session, "the dying ask")
        .await
        .expect_err("a refused execute-half settlement must close the turn, not continue");
    let told = error.to_string();
    assert!(
        told.contains("could not be ledgered") && told.contains("call-1"),
        "the surfaced failure names the refused settlement: {told}"
    );
    assert!(
        !told.contains("avoid an orphan"),
        "the diagnostic must not claim closing avoids the orphan: {told}"
    );
    assert!(
        told.contains("unanswered") || told.contains("stranded"),
        "the diagnostic states that the tool call stays unanswered: {told}"
    );

    // The very next turn repairs the stranded orphan before driving: the
    // call settles (by its evidence — it DID dispatch) and the first
    // model request of the new turn is provider-legal.
    let report = driver
        .run_turn(agent, &session, "the follow-up ask")
        .await
        .expect("the follow-up turn settles");
    assert_eq!(report.final_text, "follow-up done");

    let events = sessions.open(&session).expect("opens").events(None);
    let repaired = events.iter().any(|event| {
        matches!(
            &event.data,
            SessionEventData::ToolResult {
                call,
                outcome: prax_contract::tool::ToolOutcome::Failed {
                    error: prax_contract::error::Error::UnknownEffect { .. },
                    ..
                },
                ..
            } if call.0 == "call-1"
        )
    });
    assert!(
        repaired,
        "the closed turn's stranded call settles with its evidence: {:?}",
        events
            .iter()
            .map(|event| prax_contract::wire::tag_of(&event.data))
            .collect::<Vec<_>>()
    );

    // Turn 2's FIRST request carried a legal tool pair: every tool_use
    // answered. (Turn 1's request is requests[0]; the repair happened
    // before turn 2's first call, so requests[1] is already legal.)
    let requests = requests_log.lock().expect("request log poisoned");
    assert!(
        requests.len() >= 2,
        "two turns were driven: {}",
        requests.len()
    );
    let (uses, results) = uses_and_results(&requests[1]);
    assert_eq!(
        uses, results,
        "the follow-up request answers every tool_use — no stranded orphan reaches the provider: \
         uses {uses:?}, results {results:?}"
    );
}

/// LOW (round-3, d): a resumed turn must CONTINUE the step counter from
/// the ledger. Old behavior restarted at 1, ledgering a second
/// `step/start{turn, step 1}` inside one turn — duplicated step identity.
#[tokio::test]
async fn resume_continues_the_step_counter_from_the_ledger() {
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

    let mut starts: Vec<u64> = Vec::new();
    for event in sessions.open(&session).expect("opens").events(None) {
        if let SessionEventData::StepStart { turn, step } = event.data {
            assert_eq!(turn, TurnId(1), "one turn in this fixture");
            starts.push(step.0);
        }
    }
    assert_eq!(
        starts,
        vec![1, 2],
        "the resumed step continues at 2 — no duplicated step/start: {starts:?}"
    );
    assert_eq!(
        report.steps, 2,
        "the report counts the whole turn's steps: {}",
        report.steps
    );
}

/// An open turn whose assistant message and its `ToolCall` both landed
/// with no result after them — the durable shape of a death between
/// ledgering and settlement (in-flight execution, or the speak half's
/// crash before dispatch ever started).
fn ledgered_orphan_turn(
    handle: &prax_contract::session::SessionHandle,
    turn: TurnId,
    ask: &str,
    call: &str,
    command: &str,
) {
    let step = StepId(1);
    let tool_block = || ContentBlock::ToolCall {
        id: ToolCallId(call.to_owned()),
        name: "builtin/run".to_owned(),
        arguments: serde_json::json!({ "command": command }).to_string(),
    };
    handle
        .append(
            vec![
                SessionEventData::UserMessage {
                    message: RequestMessage::User {
                        content: vec![ContentBlock::Text {
                            text: ask.to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::TurnStart { turn },
                SessionEventData::StepStart { turn, step },
                SessionEventData::AssistantMessage {
                    turn,
                    step,
                    attempt: prax_contract::session::AttemptId(1),
                    content: vec![tool_block()],
                    usage: None,
                    surface: AssistantSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::ToolCall {
                    turn,
                    step,
                    call: ToolCallId(call.to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: serde_json::json!({ "command": command }).to_string(),
                },
            ],
            now_millis(),
        )
        .expect("ledgered-orphan crash-shaped log");
}

/// One dispatched effect with no settlement — the durable trace a crash
/// mid-execution leaves in the checkpoint ledger.
fn dispatch_operation(handle: &prax_contract::session::SessionHandle) -> OperationId {
    let operation = OperationId(uuid::Uuid::new_v4());
    handle
        .append(
            vec![
                SessionEventData::Operation(OperationEvent::Intent {
                    operation: operation.clone(),
                    input_hash: "fixture".to_owned(),
                    actor: PrincipalId("agent".to_owned()),
                    policy: PolicyRef("builtin/run".to_owned()),
                    parent: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                    before: None,
                }),
                SessionEventData::Operation(OperationEvent::Dispatched {
                    operation: operation.clone(),
                }),
            ],
            now_millis(),
        )
        .expect("dispatched operation");
    operation
}

/// A fully settled turn that dispatched one effect and closed cleanly —
/// its dispatch marker stays in the ledger forever.
fn settled_dispatched_turn(
    handle: &prax_contract::session::SessionHandle,
    turn: TurnId,
    call: &str,
    command: &str,
) {
    let step = StepId(1);
    let operation = OperationId(uuid::Uuid::new_v4());
    handle
        .append(
            vec![
                SessionEventData::TurnStart { turn },
                SessionEventData::StepStart { turn, step },
                SessionEventData::ToolCall {
                    turn,
                    step,
                    call: ToolCallId(call.to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: serde_json::json!({ "command": command }).to_string(),
                },
                SessionEventData::Operation(OperationEvent::Intent {
                    operation: operation.clone(),
                    input_hash: "fixture".to_owned(),
                    actor: PrincipalId("agent".to_owned()),
                    policy: PolicyRef("builtin/run".to_owned()),
                    parent: (
                        AgentId(uuid::Uuid::new_v4()),
                        SessionId(uuid::Uuid::new_v4()),
                    ),
                    before: None,
                }),
                SessionEventData::Operation(OperationEvent::Dispatched { operation }),
                SessionEventData::ToolResult {
                    turn,
                    step,
                    call: ToolCallId(call.to_owned()),
                    outcome: prax_contract::tool::ToolOutcome::Failed {
                        error: prax_contract::error::Error::InvalidInput {
                            detail: prax_contract::error::SafeString("fixture".to_owned()),
                        },
                        content: vec![ContentBlock::Text {
                            text: "fixture settlement".to_owned(),
                        }],
                    },
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                    },
                },
                SessionEventData::StepEnd { turn, step },
                SessionEventData::TurnEnd {
                    turn,
                    reason: prax_contract::session::TurnEndReason::Completed,
                },
            ],
            now_millis(),
        )
        .expect("settled turn with a dispatched effect");
}

/// The joined text of an outcome's content blocks — the model-facing
/// story a settlement carries.
fn text_blocks(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}
