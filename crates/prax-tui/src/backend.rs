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
    /// the transcript through `sink`.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — model failure, boot
    /// problems — as a human-readable string.
    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut dyn FnMut(crate::blocks::Block),
    ) -> Result<TurnOutcome, String>;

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
    driver: std::sync::Arc<prax_durable_react_agent_loop::ReactDriverService>,
    agents: std::sync::Arc<prax_agent_registry::registry::AgentRegistryService>,
    host: prax_core::host::Host,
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
        };
        let stack = prax::boot_stack(&config).await?;
        let driver = stack
            .ctx
            .try_service::<prax_durable_react_agent_loop::ReactDriverService>()
            .map_err(|error| format!("driver unavailable: {error}"))?;
        let agents = stack
            .ctx
            .try_service::<prax_agent_registry::registry::AgentRegistryService>()
            .map_err(|error| format!("agent registry unavailable: {error}"))?;
        Ok(Self {
            conversation: std::sync::Mutex::new(None),
            ctx: stack.ctx,
            driver,
            agents,
            host: stack.host,
            label: "glm".to_owned(),
        })
    }

    /// The live context (for tests resolving services).
    #[must_use]
    pub fn context(&self) -> &cordis_core::Context {
        &self.ctx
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
                prax_sessions::core::now_millis(),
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
        sink: &mut dyn FnMut(crate::blocks::Block),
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
}
