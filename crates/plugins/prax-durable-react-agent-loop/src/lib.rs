//! prax-durable-react-agent-loop — the agent brain: one turn from a
//! user message to a settled answer, durable across crashes.
//!
//! # What this crate is
//!
//! The `ReAct` driver. A turn is: admit the user message → steps in a loop
//! (freeze tool snapshot → assemble prompt → call the model → either run
//! the tool batch and continue, or commit the final answer and end the
//! turn). Every state transition is a session event **before** the next
//! thing happens, so a crash leaves a log whose brackets say exactly
//! where to resume — [`ReactDriver::resume`] closes dangling brackets
//! deterministically and keeps stepping.
//!
//! The **run-keeper** lives here: rate/quota failures from the model wait
//! (exponential backoff, capped, honoring the server's `Retry-After`
//! hint) and retry the *same step* until the budget runs out; context
//! overflow and fatal errors surface immediately — compacting is a later
//! plugin's job, never a blind retry.
//!
//! The model itself is the contract `ModelClient` seam: production streams
//! through `prax-llm-openai-provider`; tests script it (that is how
//! the chat tests run without a network).
//!
//! # Reading order
//!
//! 1. [`driver`] — `ReactDriver`, `run_turn`, `resume`, `ModelClient`,
//!    `BackoffPolicy`
//! 2. this module — the Cordis wiring
//!
//! The plugin publishes the CONTRACT `TurnDriverSlot`
//! (`prax/agent-driver-factory`): frontends drive it as a `TurnDriver`,
//! the composition root hands its `ChildTurnRunner` half to
//! orchestration — neither consumer names this crate.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-durable-react-agent-loop
//! cargo clippy -p prax-durable-react-agent-loop --all-targets -- -D warnings
//! ```

pub mod driver;

use std::sync::Arc;

use cordis_core::{Context, Plugin};
use prax_contract::auth::{PrincipalId, WorkspaceId};
use prax_contract::prompt::SystemPromptSlot;
use prax_contract::session::SessionStoreSlot;
use prax_contract::tool::{ToolExecutorSlot, ToolRegistrySlot};
use prax_contract::turn::TurnDriverSlot;

use crate::driver::{
    BackoffPolicy, PromptIdentity, PromptTrustSource, ReactDriver, SkillSummarySource,
};

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("agent-loop plugin failed: {0}")]
pub struct AgentLoopPluginError(pub String);

/// Cordis plugin publishing the driver over the live services. Resolve
/// after `session`, `tools`, `tool-executor`, `system-prompt`.
#[derive(Clone)]
pub struct ReactLoopPlugin {
    backoff: BackoffPolicy,
    /// The identity the prompt presents (real values wired by the
    /// composition root; `unknown` until then).
    identity: PromptIdentity,
    /// Optional per-step tool selector (None = always advertise the
    /// full set: the frozen version-A behavior).
    step_selector: Option<std::sync::Arc<dyn driver::StepSelector>>,

    /// Live skill summaries for the model prompt (see the driver).
    available_skills: Option<SkillSummarySource>,
    /// The live trust fact the file-derived prompt inputs gate on (see
    /// the driver).
    prompt_trust: Option<PromptTrustSource>,
}

impl std::fmt::Debug for ReactLoopPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReactLoopPlugin")
            .field("backoff", &self.backoff)
            .field("available_skills", &self.available_skills.is_some())
            .field("prompt_trust", &self.prompt_trust.is_some())
            .field("identity", &self.identity)
            .field("step_selector_mounted", &self.step_selector.is_some())
            .finish()
    }
}

/// Prepared input: the sealed configuration.
pub struct ReactLoopInput {
    backoff: BackoffPolicy,
    identity: PromptIdentity,
    step_selector: Option<std::sync::Arc<dyn driver::StepSelector>>,
    prompt_trust: Option<PromptTrustSource>,
}

impl std::fmt::Debug for ReactLoopInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReactLoopInput")
            .field("backoff", &self.backoff)
            .field("identity", &self.identity)
            .field("step_selector_mounted", &self.step_selector.is_some())
            .field("prompt_trust", &self.prompt_trust.is_some())
            .finish()
    }
}

impl ReactLoopPlugin {
    /// Publish the driver over `routes` with a backoff policy. Pair with
    /// [`with_identity`](Self::with_identity) so the prompt presents the
    /// REAL principal and workspace, never the `unknown` default.
    #[must_use]
    pub fn new(backoff: BackoffPolicy) -> Self {
        Self {
            backoff,
            identity: PromptIdentity::default(),
            step_selector: None,
            available_skills: None,
            prompt_trust: None,
        }
    }

    /// Wire the REAL identity the prompt presents: the principal the
    /// stack serves and the workspace the agent works in. Both render
    /// into the model-visible Context section.
    #[must_use]
    pub fn with_identity(mut self, principal: PrincipalId, workspace: WorkspaceId) -> Self {
        self.identity = PromptIdentity {
            principal,
            workspace,
        };
        self
    }

    /// Mount the per-step tool selector (version B's optimizer).
    #[must_use]
    pub fn with_step_selector(
        mut self,
        selector: std::sync::Arc<dyn driver::StepSelector>,
    ) -> Self {
        self.step_selector = Some(selector);
        self
    }

    /// Live skill summaries the driver injects into every request
    /// (rescan at each step). Wired by the composition root, which owns
    /// the shared catalogue handle.
    #[must_use]
    pub fn with_available_skills(mut self, source: SkillSummarySource) -> Self {
        self.available_skills = Some(source);
        self
    }

    /// The live trust fact the file-derived prompt inputs (workspace
    /// instructions, skill catalogue) gate on, re-read at every step.
    /// Wired by the composition root from the boot's mode composition.
    #[must_use]
    pub fn with_prompt_trust(mut self, source: PromptTrustSource) -> Self {
        self.prompt_trust = Some(source);
        self
    }
}

impl Plugin for ReactLoopPlugin {
    type Config = ();
    type Input = ReactLoopInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = AgentLoopPluginError;

    fn prepare(&self, (): ()) -> Result<ReactLoopInput, std::convert::Infallible> {
        Ok(ReactLoopInput {
            backoff: self.backoff.clone(),
            identity: self.identity.clone(),
            step_selector: self.step_selector.clone(),
            prompt_trust: self.prompt_trust.clone(),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; service resolution is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &ReactLoopInput) -> Result<(), Self::ApplyError> {
        let missing = |what: &str| {
            AgentLoopPluginError(format!("agent-loop needs {what}; spawn its plugin first"))
        };
        let sessions = ctx
            .try_service::<SessionStoreSlot>()
            .map_err(|_| missing("a session store"))?;
        // Registry, executor, and prompt arrive through the CONTRACT
        // slots (`prax/tool-registry`, `prax/tool-executor`,
        // `prax/system-prompt`): the loop names no plugin crate — any
        // implementation of the seams can sit underneath it.
        let registry = ctx
            .try_service::<ToolRegistrySlot>()
            .map_err(|_| missing("a tool registry"))?;
        let executor = ctx
            .try_service::<ToolExecutorSlot>()
            .map_err(|_| missing("a tool executor"))?;
        let prompt = ctx
            .try_service::<SystemPromptSlot>()
            .map_err(|_| missing("a system prompt service"))?;

        // The model arrives through the contract seam the LLM plugin
        // publishes (`prax/model-client`): the loop never names a
        // provider crate (audit V-03/V-04). The route travels INSIDE
        // each request, so the loop needs no routes table either.
        let model = ctx
            .try_service::<prax_contract::llm::ModelClientService>()
            .map_err(|_| missing("a model client (spawn the llm plugin)"))?;
        // The route travels with the slot (the provider resolves routes
        // by name inside each request).
        let route = model.route.clone();
        let driver = ReactDriver::new(
            Arc::clone(&sessions.store),
            Arc::clone(&registry.registry),
            Arc::clone(&executor.executor),
            Arc::clone(&prompt.prompt),
            std::sync::Arc::clone(&model.model),
            route,
            input.backoff.clone(),
        )
        .with_identity(
            input.identity.principal.clone(),
            input.identity.workspace.clone(),
        )
        .with_available_skills(
            self.available_skills
                .clone()
                .unwrap_or_else(|| std::sync::Arc::new(Vec::new)),
        )
        .with_prompt_trust(
            input
                .prompt_trust
                .clone()
                .unwrap_or_else(|| std::sync::Arc::new(|| true)),
        );
        let driver = match &input.step_selector {
            Some(selector) => driver.with_step_selector(std::sync::Arc::clone(selector)),
            None => driver,
        };
        let driver = Arc::new(driver);
        // The one driver under both contract seams; the unsized
        // coercions happen where these typed clones meet the slot's
        // fields.
        let turn_driver = Arc::clone(&driver);
        let child_runner = Arc::clone(&driver);
        let _publication = ctx
            .provide(Arc::new(TurnDriverSlot {
                driver: turn_driver,
                runner: child_runner,
            }))
            .map_err(|error| AgentLoopPluginError(error.to_string()))?;
        Ok(())
    }
}
