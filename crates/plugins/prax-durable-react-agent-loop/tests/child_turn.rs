//! Ledger item (e): the delegation budget reaches the child turn. The
//! `ChildTurnRunner` seam carries the delegator's step limit, and the
//! driver enforces it — a child stops AT its step limit, never past it.

use std::sync::Arc;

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
            schemas: vec![prax_contract::llm::ToolSchema {
                name: prax_contract::tool::NamespacedName {
                    namespace: "fake".to_owned(),
                    name: "tool".to_owned(),
                },
                description: "loops forever".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }],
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

fn child_turn_rig() -> (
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
            Arc::new(LoopingModel),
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
    let (driver, sessions, session) = child_turn_rig();
    let agent = prax_contract::session::AgentId(session.0);

    let report = driver
        .run_child_turn(
            agent,
            &session,
            "loop until the budget cuts you off",
            ChildTurnLimits { max_steps: 2 },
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
