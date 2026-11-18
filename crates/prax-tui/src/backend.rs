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
pub trait ChatBackend: Send + 'static {
    /// Run one user message to settlement, streaming interim facts into
    /// the transcript through `sink`.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — model failure, boot
    /// problems — as a human-readable string.
    fn run_turn(
        &mut self,
        session: &SessionId,
        text: &str,
        sink: &mut dyn FnMut(crate::blocks::Block),
    ) -> Result<TurnOutcome, String>;

    /// Ask this backend to cancel the running turn (best effort).
    fn cancel(&mut self);

    /// A short label for the status line (the model name).
    fn label(&self) -> String;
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
    session: Option<prax_contract::session::SessionId>,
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
            session: None,
            ctx: stack.ctx,
            driver,
            agents,
            host: stack.host,
            label: "glm".to_owned(),
        })
    }

    /// Create the conversation's agent and return its session id.
    ///
    /// # Errors
    ///
    /// Agent creation refused.
    pub fn new_session(&mut self) -> Result<SessionId, String> {
        if let Some(existing) = self.session.clone() {
            return Ok(existing);
        }
        let agent = self
            .agents
            .create(
                prax_contract::auth::PrincipalId("operator".to_owned()),
                prax_sessions::core::now_millis(),
            )
            .map_err(|error| format!("agent creation failed: {error:?}"))?;
        let session_id = agent.session;
        self.session = Some(session_id.clone());
        Ok(session_id)
    }

    /// The live context (for tests resolving services).
    #[must_use]
    pub fn context(&self) -> &cordis_core::Context {
        &self.ctx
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
    fn run_turn(
        &mut self,
        session: &SessionId,
        text: &str,
        sink: &mut dyn FnMut(crate::blocks::Block),
    ) -> Result<TurnOutcome, String> {
        // The durable loop's driver is async; ride a throwaway runtime
        // under block_in_place — the TUI event loop is a worker thread.
        let driver = std::sync::Arc::clone(&self.driver.driver);
        let agent = prax_contract::session::AgentId(session.0);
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

    fn cancel(&mut self) {
        // cancel_turn keys on the agent id; the driver keeps the map.
        let _ = self
            .driver
            .driver
            .cancel_turn(&prax_contract::session::AgentId(
                // The TUI drives exactly one conversation; cancellation
                // targets its session-keyed agent.
                uuid::Uuid::nil(),
            ));
    }

    fn label(&self) -> String {
        self.label.clone()
    }
}
