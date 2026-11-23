//! Chat backends: where turns run. Production boots the Host
//! in-process; tests script the outcomes.

use prax_contract::session::SessionId;

/// What a completed turn reports back to the UI.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// The final assistant text ("" when the turn ended without one).
    pub final_text: String,
    /// How many steps the turn took.
    pub steps: usize,
}

/// Where turns run. The in-process backend boots the full stack like
/// the CLI (no gateway; the TUI itself is the door); the scripted
/// backend drives tests.
///
/// Every method takes `&self` so one backend instance can be shared
/// between the turn worker (`run_turn`) and the UI thread (`cancel`
/// must reach a live turn — see `cancel`).
pub trait ChatBackend: Send + Sync + 'static {
    /// Mint (or return) the conversation's session id. The id is the
    /// backend's own — a fabricated one opens nothing (hunt: the
    /// driver failed every turn with "session does not exist").
    ///
    /// # Errors
    ///
    /// Agent creation refused, human-readable.
    fn new_session(&self) -> Result<SessionId, String>;

    /// Run one user message to settlement, streaming interim facts into
    /// the transcript through `sink`. `Send` because the sink rides the
    /// driver's (spawnable) turn future.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — model failure, boot
    /// problems — as a human-readable string.
    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String>;

    /// Run one user message to settlement, streaming tool calls and
    /// assistant text into `sink` AS THEY LAND (mid-turn), not just at
    /// settlement. The default delegates to [`ChatBackend::run_turn`]
    /// with the same sink — backends that only implement `run_turn`
    /// keep their exact behavior; backends with a finer-grained stream
    /// (the in-process driver, via `run_turn_with_sink`) override this.
    ///
    /// # Errors
    ///
    /// Same as [`ChatBackend::run_turn`].
    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String> {
        self.run_turn(session, text, sink)
    }

    /// Ask this backend to cancel the running turn (best effort).
    /// Callable from any thread while `run_turn` is in flight; the
    /// target is the agent this backend created — not a derived or
    /// zero id (hunt: cancelling `AgentId(nil)` cancelled nothing).
    fn cancel(&self);

    /// A short label for the status line (the model name).
    fn label(&self) -> String;
}

/// The agent/session pair minted by `new_session`.
#[derive(Debug, Clone)]
struct Conversation {
    agent: prax_contract::session::AgentId,
    session: SessionId,
}

/// The in-process backend: boots the stack (headless posture — no
/// gateway, permissive policy) and drives turns through the driver.
#[expect(
    dead_code,
    reason = "holding the Host keeps the booted stack alive; dropped = torn down"
)]
pub struct LocalBackend {
    ctx: cordis_core::Context,
    /// The conversation minted by `new_session` (None until then).
    /// Mutex: `cancel` reads it from the UI thread while the worker
    /// thread may be minting — shared `&self`, interior mutability.
    conversation: std::sync::Mutex<Option<Conversation>>,
    driver: std::sync::Arc<prax_contract::turn::TurnDriverSlot>,
    agents: std::sync::Arc<dyn prax_contract::session::AgentRegistry>,
    /// The booted host, when this backend booted one. Test assemblies
    /// that wire the services directly carry `None` — the services are
    /// `Arc`-held and need no host fibers to stay alive.
    host: Option<prax_core::host::Host>,
    label: String,
}

impl LocalBackend {
    /// Boot the stack for `workspace`; the shell opens there, logs go
    /// under `data_dir`.
    ///
    /// # Errors
    ///
    /// Any boot failure, human-readable.
    pub async fn boot(
        workspace: std::path::PathBuf,
        data_dir: std::path::PathBuf,
    ) -> Result<Self, String> {
        let config = prax::StackConfig {
            gateway: false,
            permissive: true,
            selector: false,
            workspace,
            data_dir,
            port: 0,
            token: None,
        };
        let stack = prax::boot_stack(&config).await?;
        let driver = stack
            .ctx
            .try_service::<prax_contract::turn::TurnDriverSlot>()
            .map_err(|error| format!("driver unavailable: {error}"))?;
        let agents = stack
            .ctx
            .try_service::<prax_contract::session::AgentRegistrySlot>()
            .map_err(|error| format!("agent registry unavailable: {error}"))?;
        Ok(Self {
            conversation: std::sync::Mutex::new(None),
            ctx: stack.ctx,
            driver,
            agents: std::sync::Arc::clone(&agents.registry),
            host: Some(stack.host),
            label: "glm".to_owned(),
        })
    }

    /// The live context (for tests resolving services).
    #[must_use]
    pub fn context(&self) -> &cordis_core::Context {
        &self.ctx
    }

    /// Test assembly: a backend over directly-wired services (a
    /// scripted model), with no booted host behind it.
    #[cfg(test)]
    fn for_test(
        driver: std::sync::Arc<prax_contract::turn::TurnDriverSlot>,
        agents: std::sync::Arc<dyn prax_contract::session::AgentRegistry>,
    ) -> Self {
        Self {
            conversation: std::sync::Mutex::new(None),
            ctx: cordis_core::Context::new(),
            driver,
            agents,
            host: None,
            label: "scripted".to_owned(),
        }
    }

    /// The minted conversation, if any.
    fn conversation(&self) -> Result<Option<Conversation>, String> {
        self.conversation
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| "conversation lock poisoned".to_owned())
    }
}

impl std::fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBackend")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl Drop for LocalBackend {
    fn drop(&mut self) {
        // Best-effort synchronous teardown; the caller may also call
        // `shutdown()` explicitly on the async path.
    }
}

impl ChatBackend for LocalBackend {
    fn new_session(&self) -> Result<SessionId, String> {
        if let Some(existing) = self.conversation()? {
            return Ok(existing.session);
        }
        let agent = self
            .agents
            .create(
                prax_contract::auth::PrincipalId("operator".to_owned()),
                prax_contract::session::now_millis(),
            )
            .map_err(|error| format!("agent creation failed: {error:?}"))?;
        let minted = Conversation {
            agent: agent.id.clone(),
            session: agent.session,
        };
        *self
            .conversation
            .lock()
            .map_err(|_| "conversation lock poisoned".to_owned())? = Some(minted.clone());
        Ok(minted.session)
    }

    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String> {
        // The turn runs under the agent this backend created — the
        // registry's agent id is its own uuid, NOT the session id, and
        // cancellation is keyed on it.
        let Some(conversation) = self.conversation()? else {
            return Err("no conversation: the backend has no minted session".to_owned());
        };
        // The durable loop's driver is async; ride a throwaway runtime
        // under block_in_place — the turn worker is a plain thread, and
        // blocking outside any runtime is a passthrough there.
        let driver = std::sync::Arc::clone(&self.driver.driver);
        let agent = conversation.agent;
        tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime
                .block_on(async move {
                    let report = driver
                        .run_turn(agent, session, text)
                        .await
                        .map_err(|error| format!("turn failed: {error:?}"))?;
                    Ok(TurnOutcome {
                        final_text: report.final_text,
                        steps: report.steps,
                    })
                })
                .inspect(|_| {
                    sink(crate::blocks::Block::Note("turn settled".to_owned()));
                })
        })
    }

    fn cancel(&self) {
        // cancel_turn keys on the agent id this backend created.
        if let Ok(Some(conversation)) = self.conversation.lock().map(|guard| guard.clone()) {
            let _ = self.driver.driver.cancel_turn(&conversation.agent);
        }
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String> {
        let Some(conversation) = self.conversation()? else {
            return Err("no conversation: the backend has no minted session".to_owned());
        };
        let driver = std::sync::Arc::clone(&self.driver.driver);
        let agent = conversation.agent;
        // Same runtime bridge as `run_turn`: the driver is async, the
        // turn worker is a plain thread (`block_in_place` is a
        // passthrough there) and a fresh single-threaded runtime
        // drives the turn while every driver event forwards into the
        // caller's sink as it lands.
        tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(async move {
                let report = driver
                    .run_turn_with_sink(agent, session, text, &mut |event| {
                        if let Some(block) = block_of_event(event) {
                            sink(block);
                        }
                    })
                    .await
                    .map_err(|error| format!("turn failed: {error:?}"))?;
                Ok(TurnOutcome {
                    final_text: report.final_text,
                    steps: report.steps,
                })
            })
        })
    }
}

/// The transcript block one driver event lands as — `None` for an
/// event this TUI version does not know (the enum is
/// `#[non_exhaustive]`; newer drivers may emit more).
fn block_of_event(event: prax_contract::turn::TurnEvent) -> Option<crate::blocks::Block> {
    use prax_contract::turn::TurnEvent;
    match event {
        // The result body is unknown at call time; the block arrives
        // when the call lands, not after the turn.
        TurnEvent::ToolCall { name, summary } => Some(crate::blocks::Block::ToolCall {
            name,
            summary,
            body: String::new(),
            expanded: false,
        }),
        TurnEvent::AssistantText { text } => Some(crate::blocks::Block::Assistant(text)),
        TurnEvent::Settled => Some(crate::blocks::Block::Note("turn settled".to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use prax_agent_registry::registry::AgentRegistryService;
    use prax_contract::llm::{
        AssembledAttempt, ContentBlock, FinishReason, ModelClient, ModelRoute,
    };
    use prax_contract::orchestration::ChildTurnRunner;
    use prax_contract::prompt::SystemPrompt;
    use prax_contract::session::SessionStore;
    use prax_contract::tool::{ToolExecutor, ToolRegistry};
    use prax_durable_react_agent_loop::driver::{BackoffPolicy, ReactDriver};
    use prax_sessions::core::{InMemorySink, SessionCore};
    use prax_tools::executor::ToolExecutorService;
    use prax_tools::registry::ToolRegistryService;

    use super::{ChatBackend, LocalBackend};

    /// A scripted model: pops one response per call (the driver crate's
    /// chat-rig shape) — the real network is never involved.
    struct ScriptedModel {
        responses: Mutex<Vec<Result<AssembledAttempt, prax_contract::llm::LlmFailure>>>,
    }

    impl std::fmt::Debug for ScriptedModel {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ScriptedModel").finish_non_exhaustive()
        }
    }

    impl ModelClient for ScriptedModel {
        fn complete<'a>(
            &'a self,
            _request: &'a prax_contract::llm::LlmRequest,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<AssembledAttempt, prax_contract::llm::LlmFailure>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let next = self.responses.lock().expect("script lock").pop();
                next.expect("the script ran dry")
            })
        }
    }

    /// The in-process backend forwards every driver event into the
    /// caller's sink as it lands: the tool block arrives when the call
    /// is ledgered (mid-turn), the text when its message commits, and
    /// the settle note closes the stream. Red on old code: the backend
    /// streamed nothing (one synthetic note after settlement).
    #[test]
    fn local_backend_forwards_driver_events_to_the_sink() {
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        // An EMPTY registry on purpose: the ToolCall event fires when
        // the call is LEDGERED, before any execution — whether or not
        // the tool exists must not change what the sink observes.
        let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
        let executor: Arc<dyn ToolExecutor> =
            Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
        let prompt: Arc<dyn SystemPrompt> = Arc::new(
            prax_system_prompt::prompt::SystemPromptService::new("test".to_owned()),
        );
        let model: Arc<dyn ModelClient> = Arc::new(ScriptedModel {
            responses: Mutex::new(vec![
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::Text {
                        text: "all done".to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: None,
                    chunks: Vec::new(),
                }),
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::ToolCall {
                        id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                        name: "builtin/run".to_owned(),
                        arguments: r#"{"command":"pwd"}"#.to_owned(),
                    }],
                    finish: FinishReason::ToolCalls,
                    usage: None,
                    chunks: Vec::new(),
                }),
            ]),
        });
        let driver = Arc::new(ReactDriver::new(
            Arc::clone(&sessions),
            registry,
            executor,
            prompt,
            model,
            ModelRoute {
                provider: "scripted".to_owned(),
                model: "scripted".to_owned(),
            },
            BackoffPolicy::default(),
        ));
        let runner: Arc<dyn ChildTurnRunner> = std::sync::Arc::<ReactDriver>::clone(&driver);
        let backend = LocalBackend::for_test(
            Arc::new(prax_contract::turn::TurnDriverSlot { driver, runner }),
            Arc::new(AgentRegistryService::new(Arc::clone(&sessions))),
        );
        let session = backend.new_session().expect("session mints");

        let blocks = Mutex::new(Vec::new());
        let outcome = backend
            .run_turn_streaming(&session, "run pwd", &mut |block| {
                blocks.lock().expect("sink lock").push(block);
            })
            .expect("turn settles");
        assert_eq!(outcome.final_text, "all done", "the report is the driver's");
        assert_eq!(outcome.steps, 2, "one tool step, one final step");

        // Landing order: tool block, text, settle note.
        let blocks = blocks.into_inner().expect("sink lock");
        assert_eq!(blocks.len(), 3, "every landing forwarded once: {blocks:?}");
        assert!(
            matches!(&blocks[0], crate::blocks::Block::ToolCall { name, summary, .. }
                if name.as_str() == "builtin/run" && summary.contains("pwd")),
            "the tool call landed with an argument summary: {blocks:?}"
        );
        assert!(
            matches!(&blocks[1], crate::blocks::Block::Assistant(text) if text.as_str() == "all done"),
            "the final text landed as its own block: {blocks:?}"
        );
        assert!(
            matches!(&blocks[2], crate::blocks::Block::Note(note) if note.contains("settled")),
            "the stream closes with the settle note: {blocks:?}"
        );
    }
}
