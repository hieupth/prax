//! The driver over the CONTRACT seams: registry, executor, and prompt
//! arrive as `prax_contract` trait objects from test-local FAKES — no
//! concrete plugin type appears anywhere in this file. That is the
//! consumer-half proof of the seam hoist (audit V-07): the loop runs on
//! any implementation of the seams, not only the `tools` /
//! `system-prompt` plugins' concrete services.

use std::sync::Arc;

use cordis_core::Service;
use prax_contract::error::Error;
use prax_contract::llm::{
    AssembledAttempt, ContentBlock, FinishReason, LlmRequest, ModelClient, ModelRoute,
};
use prax_contract::prompt::{Prompt, PromptRequest, SystemPrompt};
use prax_contract::session::SessionStore;
use prax_contract::session::{SessionEventData, Timestamp};
use prax_contract::tool::{
    Registration, ResolvedTool, SettledCall, ToolDefinition, ToolExecutor, ToolImpl, ToolRegistry,
    ToolSnapshot,
};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};

/// A scripted model: one tool call, then the final answer.
struct ScriptedModel;

impl ModelClient for ScriptedModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            static STEP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let step = STEP.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let content = if step == 0 {
                vec![ContentBlock::ToolCall {
                    id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                    name: "fake/tool".to_owned(),
                    arguments: "{}".to_owned(),
                }]
            } else {
                vec![ContentBlock::Text {
                    text: "settled through the seams".to_owned(),
                }]
            };
            Ok(AssembledAttempt {
                content,
                finish: if step == 0 {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                },
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// A fake registry: only the contract trait, serving one canned tool.
struct FakeRegistry;

impl ToolRegistry for FakeRegistry {
    fn register(&self, _tool: Arc<dyn ToolImpl>) -> Result<Registration, Error> {
        Err(Error::Conflict {
            reason: prax_contract::error::SafeString("the fake registers nothing".to_owned()),
        })
    }

    fn snapshot(&self) -> ToolSnapshot {
        ToolSnapshot {
            generation: prax_contract::tool::Generation(3),
            version: 1,
            schemas: vec![prax_contract::llm::ToolSchema {
                name: prax_contract::tool::NamespacedName {
                    namespace: "fake".to_owned(),
                    name: "tool".to_owned(),
                },
                description: "served by the fake".to_owned(),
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
                "served by the fake",
                serde_json::json!({ "type": "object" }),
            ),
            implementation: Arc::new(FakeTool),
        })
    }
}

/// The tool the fake registry serves.
struct FakeTool;

impl ToolImpl for FakeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            prax_contract::tool::NamespacedName {
                namespace: "fake".to_owned(),
                name: "tool".to_owned(),
            },
            "served by the fake",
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

/// A fake executor: only the contract trait.
struct FakeExecutor;

impl ToolExecutor for FakeExecutor {
    fn execute(&self, batch: &prax_contract::tool::ToolBatch, _now: Timestamp) -> Vec<SettledCall> {
        batch
            .calls
            .iter()
            .map(|call| SettledCall {
                call: call.call_id.clone(),
                outcome: prax_contract::tool::ToolOutcome::Succeeded {
                    value: serde_json::json!({ "via": "fake-executor" }),
                    content: vec![ContentBlock::Text {
                        text: "settled by the fake executor".to_owned(),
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

/// A fake prompt assembler: only the contract trait.
struct FakePrompt;

impl SystemPrompt for FakePrompt {
    fn assemble(&self, _request: &PromptRequest, _snapshot: &ToolSnapshot) -> Prompt {
        Prompt {
            text: "fake system prompt".to_owned(),
            digest: 42,
        }
    }
}

#[tokio::test]
async fn the_driver_runs_entirely_over_the_contract_seams() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();

    // Concrete-free wiring: fakes behind the three contract traits.
    let driver = ReactDriver::new(
        Arc::clone(&sessions),
        Arc::new(FakeRegistry),
        Arc::new(FakeExecutor),
        Arc::new(FakePrompt),
        Arc::new(ScriptedModel),
        ModelRoute {
            provider: "scripted".to_owned(),
            model: "scripted".to_owned(),
        },
        BackoffPolicy {
            base: std::time::Duration::from_millis(1),
            ceiling: std::time::Duration::from_millis(5),
            max_attempts: 3,
        },
    );
    let agent = prax_contract::session::AgentId(session.0);
    let report = driver
        .run_turn(agent.clone(), &session, "run the fake tool")
        .await
        .expect("the turn settles over the fakes");

    assert_eq!(report.final_text, "settled through the seams");
    let handle = sessions.open(&session).expect("reopen");
    let results: Vec<_> = handle
        .events(None)
        .into_iter()
        .filter(|event| matches!(event.data, SessionEventData::ToolResult { .. }))
        .collect();
    assert_eq!(
        results.len(),
        1,
        "the fake executor's settlement reached the ledger"
    );
    let closes: Vec<_> = handle
        .events(None)
        .into_iter()
        .filter(|event| matches!(event.data, SessionEventData::TurnEnd { .. }))
        .collect();
    assert_eq!(closes.len(), 1, "the turn closed exactly once");
}

#[test]
fn the_slots_publish_under_the_catalogue_names() {
    assert_eq!(
        <prax_contract::tool::ToolRegistrySlot as Service>::NAME,
        "prax/tool-registry"
    );
    assert_eq!(
        <prax_contract::tool::ToolExecutorSlot as Service>::NAME,
        "prax/tool-executor"
    );
    assert_eq!(
        <prax_contract::prompt::SystemPromptSlot as Service>::NAME,
        "prax/system-prompt"
    );
}

/// A prompt seam that records every request, so a test can inspect the
/// identity the driver actually presents to the model. The log is shared
/// with the test through its own handle — the seam object itself is
/// consumed as the trait object.
struct CapturingPrompt(std::sync::Arc<std::sync::Mutex<Vec<PromptRequest>>>);

impl SystemPrompt for CapturingPrompt {
    fn assemble(&self, request: &PromptRequest, _snapshot: &ToolSnapshot) -> Prompt {
        self.0
            .lock()
            .expect("capture lock poisoned")
            .push(request.clone());
        Prompt {
            text: "identity probe".to_owned(),
            digest: 1,
        }
    }
}

/// A model that stops after one step — the identity probe needs a
/// single prompt assembly, no tools.
struct OneStopModel;

impl ModelClient for OneStopModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "identity ok".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// MED (round-3, b): the prompt renders the principal and workspace into
/// the model-visible Context section, so the values must be the REAL
/// identity the composition root wired — never the hardcoded
/// `"agent"`/`"workspace"` stand-ins. Unwired, the driver renders
/// `unknown` — honest about not knowing.
#[tokio::test]
async fn the_prompt_presents_the_wired_identity_not_stand_ins() {
    use prax_contract::auth::{PrincipalId, WorkspaceId};

    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();

    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(CapturingPrompt(Arc::clone(&log)));
    let driver = ReactDriver::new(
        Arc::clone(&sessions),
        Arc::new(FakeRegistry),
        Arc::new(FakeExecutor),
        prompt,
        Arc::new(OneStopModel),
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
    .with_identity(
        PrincipalId("operator".to_owned()),
        WorkspaceId("/ws/repo".to_owned()),
    );

    let report = driver
        .run_turn(
            prax_contract::session::AgentId(session.0),
            &session,
            "who are you",
        )
        .await
        .expect("the turn settles");
    assert_eq!(report.final_text, "identity ok");

    let requests = log.lock().expect("capture lock poisoned");
    assert!(
        !requests.is_empty(),
        "the prompt seam was consulted at least once"
    );
    for request in requests.iter() {
        assert_eq!(
            request.principal.0, "operator",
            "the REAL principal reaches the prompt, never a stand-in"
        );
        assert_eq!(
            request.workspace.0, "/ws/repo",
            "the REAL workspace reaches the prompt, never a stand-in"
        );
    }
}
