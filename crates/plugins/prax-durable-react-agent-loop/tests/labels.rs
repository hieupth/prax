//! Error labels name the part that failed: the session store is blamed
//! only when the session store refused something.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use prax_contract::llm::{ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelRoute};
use prax_contract::session::{AgentId, SessionStore, Timestamp};
use prax_contract::tool::{
    NamespacedName, SettledCall, ToolBatch, ToolDefinition, ToolExecutor, ToolImpl, ToolOutcome,
};
use prax_contract::turn::TurnError;
use prax_durable_react_agent_loop::driver::{
    AssembledAttempt, BackoffPolicy, ModelClient, ReactDriver,
};
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::registry::ToolRegistryService;

/// A scripted model with ONE response: a call to `builtin/run`.
struct OneToolCall;

impl ModelClient for OneToolCall {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>
    {
        Box::pin(async {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::ToolCall {
                    id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                    name: "builtin/run".to_owned(),
                    arguments: serde_json::json!({ "command": "echo hi" }).to_string(),
                }],
                finish: FinishReason::ToolCalls,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// The executor's task dies: the infrastructure under the turn failed.
struct PanickingExecutor;

impl ToolExecutor for PanickingExecutor {
    fn execute(&self, _batch: &ToolBatch, _now: Timestamp) -> Vec<SettledCall> {
        panic!("executor exploded");
    }
}

/// Registered so the model's call names a known tool; never reached.
struct Placeholder;

impl ToolImpl for Placeholder {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "builtin".to_owned(),
                name: "run".to_owned(),
            },
            "placeholder",
            serde_json::json!({ "type": "object" }),
        )
    }
    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        panic!("never reached: the executor panics before any tool runs")
    }
}

/// A panicked tool task used to surface as "session store: persistence
/// failed: tool execution task panicked" — the store refused nothing.
/// The label names the execution infrastructure, and the session-store
/// wording is reserved for store refusals.
#[tokio::test]
async fn a_panicking_tool_task_is_not_blamed_on_the_session_store() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let registry = Arc::new(ToolRegistryService::new());
    registry.register(Arc::new(Placeholder)).expect("registers");
    let prompt = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = ReactDriver::new(
        Arc::clone(&sessions),
        registry,
        Arc::new(PanickingExecutor),
        prompt,
        Arc::new(OneToolCall),
        ModelRoute {
            provider: "scripted".to_owned(),
            model: "scripted".to_owned(),
        },
        BackoffPolicy {
            base: Duration::from_millis(1),
            ceiling: Duration::from_millis(5),
            max_attempts: 5,
        },
    );
    let error = driver
        .run_turn(AgentId(session.0), &session, "run it")
        .await
        .expect_err("the tool task panicked");
    assert!(
        matches!(error, TurnError::Infrastructure { .. }),
        "got {error:?}"
    );
    let text = error.to_string();
    assert!(
        text.starts_with("turn execution failed: tool execution task panicked"),
        "{text}"
    );
    assert!(
        !text.contains("session store") && !text.contains("persistence failed"),
        "the store refused nothing: {text}"
    );
}
