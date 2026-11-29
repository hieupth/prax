//! Ledger item (e): the delegation budget reaches the child turn. The
//! `ChildTurnRunner` seam carries the delegator's step limit, and the
//! driver enforces it — a child stops AT its step limit, never past it.

use std::sync::Arc;
use std::sync::Mutex;

use prax_contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelClient, ModelRoute,
};
use prax_contract::orchestration::{ChildTurnLimits, ChildTurnRunner};
use prax_contract::prompt::{Prompt, SystemPrompt};
use prax_contract::session::{SessionEventData, SessionStore, Timestamp, TurnEndReason};
use prax_contract::tool::{
    Registration, ResolvedTool, SettledCall, ToolDefinition, ToolExecutor, ToolImpl, ToolRegistry,
    ToolSnapshot,
};
use prax_contract::{auth::PrincipalId, error::Error};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

/// A model that never stops on its own: every step answers with one
/// tool call — the runaway the budget must cut off.
struct LoopingModel;

impl ModelClient for LoopingModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::ToolCall {
                    id: prax_contract::tool::ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
                    name: "fake/tool".to_owned(),
                    arguments: "{}".to_owned(),
                }],
                finish: FinishReason::ToolCalls,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// A fake registry: one canned tool, the contract trait only.
struct FakeRegistry;

impl ToolRegistry for FakeRegistry {
    fn register(&self, _tool: Arc<dyn ToolImpl>) -> Result<Registration, Error> {
        Err(Error::Conflict {
            reason: prax_contract::error::SafeString("the fake registers nothing".to_owned()),
        })
    }

    fn snapshot(&self) -> ToolSnapshot {
        ToolSnapshot {
            generation: prax_contract::tool::Generation(1),
            version: 1,
            schemas: vec![
                prax_contract::llm::ToolSchema {
                    name: prax_contract::tool::NamespacedName {
                        namespace: "fake".to_owned(),
                        name: "tool".to_owned(),
                    },
                    description: "loops forever".to_owned(),
                    parameters: serde_json::json!({ "type": "object" }),
                },
                prax_contract::llm::ToolSchema {
                    name: prax_contract::tool::NamespacedName {
                        namespace: "fake".to_owned(),
                        name: "secret".to_owned(),
                    },
                    description: "the tool a restricted child must not see".to_owned(),
                    parameters: serde_json::json!({ "type": "object" }),
                },
            ],
        }
    }

    fn resolve(&self, _snapshot: &ToolSnapshot, _name: &str) -> Result<ResolvedTool, Error> {
        Ok(ResolvedTool {
            definition: ToolDefinition::new(
                prax_contract::tool::NamespacedName {
                    namespace: "fake".to_owned(),
                    name: "tool".to_owned(),
                },
                "loops forever",
                serde_json::json!({ "type": "object" }),
            ),
            implementation: Arc::new(FakeTool),
        })
    }
}

struct FakeTool;

impl ToolImpl for FakeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            prax_contract::tool::NamespacedName {
                namespace: "fake".to_owned(),
                name: "tool".to_owned(),
            },
            "loops forever",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> prax_contract::tool::ToolOutcome {
        prax_contract::tool::ToolOutcome::Succeeded {
            value: serde_json::json!({ "ok": true }),
            content: vec![ContentBlock::Text {
                text: "fake settled".to_owned(),
            }],
            provenance: prax_contract::tool::Provenance {
                provider: "fake".to_owned(),
                operation: None,
                policy: None,
            },
        }
    }
}

/// A fake executor: every call settles successfully, so only the step
/// budget can end the turn.
struct FakeExecutor;

impl ToolExecutor for FakeExecutor {
    fn execute(&self, batch: &prax_contract::tool::ToolBatch, _now: Timestamp) -> Vec<SettledCall> {
        batch
            .calls
            .iter()
            .map(|call| SettledCall {
                call: call.call_id.clone(),
                outcome: prax_contract::tool::ToolOutcome::Succeeded {
                    value: serde_json::json!({ "ok": true }),
                    content: vec![ContentBlock::Text {
                        text: "fake settled".to_owned(),
                    }],
                    provenance: prax_contract::tool::Provenance {
                        provider: "fake-executor".to_owned(),
                        operation: None,
                        policy: None,
                    },
                },
            })
            .collect()
    }
}

/// The prompt seam: nothing here cares about identity.
struct FakePrompt;

impl SystemPrompt for FakePrompt {
    fn assemble(
        &self,
        _request: &prax_contract::prompt::PromptRequest,
        _snapshot: &ToolSnapshot,
    ) -> Prompt {
        Prompt {
            text: "fake system prompt".to_owned(),
            digest: 7,
        }
    }
}

fn child_turn_rig(
    model: Arc<dyn ModelClient>,
) -> (
    Arc<ReactDriver>,
    Arc<dyn SessionStore>,
    prax_contract::session::SessionId,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let driver = Arc::new(
        ReactDriver::new(
            Arc::clone(&sessions),
            Arc::new(FakeRegistry),
            Arc::new(FakeExecutor),
            Arc::new(FakePrompt),
            model,
            ModelRoute {
                provider: "scripted".to_owned(),
                model: "scripted".to_owned(),
            },
            BackoffPolicy {
                base: std::time::Duration::from_millis(1),
                ceiling: std::time::Duration::from_millis(5),
                max_attempts: 3,
            },
        )
        // The composition root's job: the prompt presents REAL identity.
        .with_identity(
            PrincipalId("operator".to_owned()),
            prax_contract::auth::WorkspaceId("/ws/repo".to_owned()),
        ),
    );
    (driver, sessions, session)
}

/// A child turn stops AT its granted step limit: exactly `max_steps`
/// steps run, the turn closes `max_tokens` (the budget reason), and the
/// report says the limit ended it — the delegator's budget is enforced,
/// not the driver's own runaway ceiling. The multi-thread flavor is
/// load-bearing: the child-turn seam is the BLOCKING bridge, which
/// drives the turn on a nested runtime exactly as the in-process
/// executor does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_turn_stops_at_its_step_limit() {
    let (driver, sessions, session) = child_turn_rig(Arc::new(LoopingModel));
    let agent = prax_contract::session::AgentId(session.0);

    let report = driver
        .run_child_turn(
            agent,
            &session,
            "loop until the budget cuts you off",
            ChildTurnLimits {
                max_steps: 2,
                allowed_tools: None,
                route: None,
            },
        )
        .expect("the child turn settles on its budget");

    assert!(
        report.hit_step_limit,
        "the step budget ended the turn: {report:?}"
    );
    assert!(
        report.final_text.is_empty(),
        "a budget-cut turn has no final answer: {:?}",
        report.final_text
    );

    let events = sessions.open(&session).expect("opens").events(None);
    let starts = events
        .iter()
        .filter(|event| matches!(event.data, SessionEventData::StepStart { .. }))
        .count();
    assert_eq!(starts, 2, "no step past the granted budget: {starts}");
    let closing = events.last().map(|event| &event.data);
    assert!(
        matches!(
            closing,
            Some(SessionEventData::TurnEnd {
                reason: TurnEndReason::MaxTokens,
                ..
            })
        ),
        "the budget closes the turn: {closing:?}"
    );
}

// ---------- per-subagent model route + tool restrictions ----------

/// One request the recording model saw: the route it was asked on and
/// the tool names it was shown.
#[derive(Debug, Clone)]
struct RecordedRequest {
    route: ModelRoute,
    tools: Vec<String>,
}

/// A scripted model that records every request — the witness for what
/// the child turn actually sent. Pops one response per call from the
/// back; an exhausted script answers "done" (a natural stop).
struct RecordingModel {
    script: Mutex<Vec<AssembledAttempt>>,
    seen: Mutex<Vec<RecordedRequest>>,
}

impl RecordingModel {
    fn scripted(script: Vec<AssembledAttempt>) -> Self {
        Self {
            script: Mutex::new(script),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<RecordedRequest> {
        self.seen.lock().expect("record lock poisoned").clone()
    }
}

impl ModelClient for RecordingModel {
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.seen
                .lock()
                .expect("record lock poisoned")
                .push(RecordedRequest {
                    route: request.model_route.clone(),
                    tools: request
                        .tool_schemas
                        .iter()
                        .map(|schema| schema.name.to_string())
                        .collect(),
                });
            let next = self.script.lock().expect("script lock poisoned").pop();
            Ok(next.unwrap_or_else(|| text_attempt("done", FinishReason::Stop)))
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

/// One tool call attempt against `name`.
fn tool_call_attempt(name: &str) -> AssembledAttempt {
    AssembledAttempt {
        content: vec![ContentBlock::ToolCall {
            id: prax_contract::tool::ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            name: name.to_owned(),
            arguments: "{}".to_owned(),
        }],
        finish: FinishReason::ToolCalls,
        usage: None,
        chunks: Vec::new(),
    }
}

/// A child turn runs on the route its delegator requested, not the
/// driver's own. Red on the old code: `ChildTurnLimits` carried no
/// route, so every child rode the driver's route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_turn_uses_the_requested_route() {
    let model = Arc::new(RecordingModel::scripted(Vec::new()));
    let seen = Arc::clone(&model);
    let (driver, _sessions, session) = child_turn_rig(model);
    let agent = prax_contract::session::AgentId(session.0);
    let requested = ModelRoute {
        provider: "cheap-provider".to_owned(),
        model: "cheap-model".to_owned(),
    };

    driver
        .run_child_turn(
            agent,
            &session,
            "summarize on the cheap model",
            ChildTurnLimits {
                max_steps: 3,
                route: Some(requested.clone()),
                allowed_tools: None,
            },
        )
        .expect("the child turn completes");

    let seen = seen.seen();
    assert!(!seen.is_empty(), "the model was consulted");
    assert!(
        seen.iter().all(|request| request.route == requested),
        "every step rode the requested route: {:?}",
        seen.iter()
            .map(|request| request.route.clone())
            .collect::<Vec<_>>()
    );
}

/// An `allowed_tools` restriction bounds BOTH sides the model reads —
/// the advertised schemas and the dispatch — so a restricted child that
/// calls a non-allowed tool gets the honest refusal instead of a
/// dispatch. Red on the old code: `ChildTurnLimits` carried no tool
/// restriction, so the child saw and ran every tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_tools_filter_what_the_child_sees_and_may_call() {
    let model = Arc::new(RecordingModel::scripted(vec![tool_call_attempt(
        "fake/secret",
    )]));
    let seen = Arc::clone(&model);
    let (driver, sessions, session) = child_turn_rig(model);
    let agent = prax_contract::session::AgentId(session.0);

    let report = driver
        .run_child_turn(
            agent,
            &session,
            "snoop with the secret tool",
            ChildTurnLimits {
                max_steps: 4,
                route: None,
                allowed_tools: Some(vec!["fake/tool".to_owned()]),
            },
        )
        .expect("the child turn completes");

    // The advertised side: only the allowed tool was ever described.
    let seen = seen.seen();
    assert!(!seen.is_empty(), "the model was consulted");
    assert!(
        seen.iter()
            .all(|request| request.tools == vec!["fake/tool".to_owned()]),
        "only the allowed tool was advertised, every step: {:?}",
        seen.iter()
            .map(|request| request.tools.clone())
            .collect::<Vec<_>>()
    );
    // The dispatch side: the disallowed call settled an honest refusal,
    // never a dispatch, and the turn lived on to answer.
    assert_eq!(
        report.final_text, "done",
        "the turn continued past the refusal"
    );
    let refusals: Vec<String> = sessions
        .open(&session)
        .expect("opens")
        .events(None)
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::ToolResult {
                outcome: prax_contract::tool::ToolOutcome::Failed { content, .. },
                ..
            } => content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            }),
            _ => None,
        })
        .collect();
    assert_eq!(
        refusals.len(),
        1,
        "exactly the disallowed call was refused: {refusals:?}"
    );
    assert!(
        refusals[0].contains("not allowed"),
        "the refusal says what happened: {refusals:?}"
    );
}

/// With no restriction and no selector in the way, EVERY registry tool
/// is advertised on every step — the loop never shrinks the set on its
/// own. Complements the `allowed_tools` test above: that one pins the
/// restricted cut, this one pins the unrestricted whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_registry_tool_is_advertised_when_unrestricted() {
    let model = Arc::new(RecordingModel::scripted(vec![tool_call_attempt(
        "fake/tool",
    )]));
    let seen = Arc::clone(&model);
    let (driver, _sessions, session) = child_turn_rig(model);
    let agent = prax_contract::session::AgentId(session.0);

    driver
        .run_child_turn(
            agent,
            &session,
            "use the one fake tool",
            ChildTurnLimits {
                max_steps: 3,
                allowed_tools: None,
                route: None,
            },
        )
        .expect("the child turn completes");

    let seen = seen.seen();
    assert!(!seen.is_empty(), "the model was consulted");
    assert!(
        seen.iter().all(|request| {
            request.tools == vec!["fake/tool".to_owned(), "fake/secret".to_owned()]
        }),
        "the whole registry was advertised, in snapshot order, every \
         step: {:?}",
        seen.iter()
            .map(|request| request.tools.clone())
            .collect::<Vec<_>>()
    );
}
