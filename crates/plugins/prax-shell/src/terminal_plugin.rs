//! prax-terminal-linux — per-agent persistent bash contexts.
//!
//! # What this crate is
//!
//! The terminal plugin: every agent gets its own shell context — working
//! directory and exported variables survive across commands — while each
//! command runs in its **own process group** so a timeout reaps the whole
//! tree, and output is bounded (256 KiB default) so one chatty command
//! cannot blow the model's context.
//!
//! What this M1 engine deliberately is **not**: a full PTY. There is no
//! interactive stdin, no terminal emulation — commands are batch bash
//! invocations with context carried between them. A real PTY layer can
//! land behind the same seam without changing callers.
//!
//! The plugin publishes its engine behind the CONTRACT terminal seam
//! (`prax/terminal-executor`) and nothing else: plugins that run
//! commands resolve that slot, never this crate — plugins never depend
//! on plugins (audit V-12). The engine's concrete type is not a service
//! (it used to be published as `prax/terminal`, which nothing resolved),
//! so an engine that publishes only the seam is a complete provider.
//!
//! # Reading order
//!
//! 1. `terminal` — `TerminalService::run`, `TerminalOutcome`
//! 2. this module — the Cordis wiring
//!
//! # Quick tour
//!
//! ```
//! use prax_contract::session::AgentId;
//! use prax_shell::terminal::TerminalService;
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let terminal = Arc::new(TerminalService::default());
//! let agent = AgentId(uuid::Uuid::new_v4());
//!
//! // Context persists across calls:
//! terminal.run(&agent, "cd /tmp && export NOTE=hi", Duration::from_secs(5))?;
//! let outcome = terminal.run(&agent, "pwd", Duration::from_secs(5))?;
//! assert!(outcome.output.contains("/tmp"), "cwd persisted: {}", outcome.output);
//! # Ok(())
//! # }
//! ```
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-terminal-linux
//! cargo clippy -p prax-terminal-linux --all-targets -- -D warnings
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use cordis_core::{Context, Plugin};

use crate::terminal::TerminalService;

/// Failure while publishing the service.
#[derive(Debug, thiserror::Error)]
#[error("terminal plugin failed: {0}")]
pub struct TerminalPluginError(pub String);

/// Cordis plugin publishing the terminal engine behind the seam.
#[derive(Debug, Clone, Default)]
pub struct TerminalPlugin {
    /// Where fresh agent contexts start; `None` means `$HOME`.
    default_cwd: Option<PathBuf>,
}

/// Prepared input: the sealed service.
#[derive(Debug)]
pub struct TerminalInput {
    service: Arc<TerminalService>,
}

impl TerminalPlugin {
    /// Publish with the default output bound (256 KiB); fresh agent
    /// contexts start in `$HOME`.
    #[must_use]
    pub fn new() -> Self {
        Self { default_cwd: None }
    }

    /// Publish with fresh agent contexts starting in `default_cwd` —
    /// the workspace baseline a coding agent expects.
    #[must_use]
    pub fn with_default_cwd(default_cwd: impl Into<PathBuf>) -> Self {
        Self {
            default_cwd: Some(default_cwd.into()),
        }
    }
}

/// The concrete engine wearing the contract seam (audit V-12): a thin
/// adapter that puts [`TerminalService`] behind the
/// `prax/terminal-executor` seam, translating the engine's outcome and
/// error kinds into the contract vocabulary. Kept here, at publication,
/// so consumers never learn the concrete type exists.
pub struct ConcreteTerminalExecutor {
    /// The engine being adapted onto the contract seam.
    pub engine: Arc<TerminalService>,
}

impl std::fmt::Debug for ConcreteTerminalExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConcreteTerminalExecutor")
            .field("engine", &self.engine)
            .finish()
    }
}

impl prax_contract::terminal::TerminalExecutor for ConcreteTerminalExecutor {
    fn run(
        &self,
        agent: &prax_contract::session::AgentId,
        command: &str,
        timeout: std::time::Duration,
    ) -> Result<prax_contract::terminal::TerminalOutput, prax_contract::terminal::TerminalFailure>
    {
        adapt(self.engine.run(agent, command, timeout))
    }

    fn run_cancellable(
        &self,
        agent: &prax_contract::session::AgentId,
        command: &str,
        timeout: std::time::Duration,
        token: &prax_contract::tool::CancellationToken,
    ) -> Result<prax_contract::terminal::TerminalOutput, prax_contract::terminal::TerminalFailure>
    {
        adapt(self.engine.run_cancellable(agent, command, timeout, token))
    }
}

/// Translate the engine's outcome and error kinds into the contract
/// vocabulary, `cancelled` included.
fn adapt(
    outcome: Result<crate::terminal::TerminalOutcome, crate::terminal::TerminalError>,
) -> Result<prax_contract::terminal::TerminalOutput, prax_contract::terminal::TerminalFailure> {
    use crate::terminal::TerminalError;
    use prax_contract::terminal::{TerminalFailure, TerminalOutput};
    match outcome {
        Ok(outcome) => Ok(TerminalOutput {
            output: outcome.output,
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
            truncated: outcome.truncated,
            cancelled: outcome.cancelled,
        }),
        Err(error) => Err(match error {
            // A state-directory refusal is a cannot-start failure: the
            // engine refuses to spawn anything rather than run from a
            // state directory it cannot trust (F1), and the contract
            // vocabulary has exactly one such kind.
            TerminalError::Spawn(detail) | TerminalError::StateDir(detail) => {
                TerminalFailure::Spawn(detail)
            }
            TerminalError::Wait(detail) => TerminalFailure::Wait(detail),
        }),
    }
}

impl Plugin for TerminalPlugin {
    type Config = ();
    type Input = TerminalInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = TerminalPluginError;

    fn prepare(&self, (): ()) -> Result<TerminalInput, std::convert::Infallible> {
        let service = match &self.default_cwd {
            Some(cwd) => TerminalService::with_default_cwd(cwd.clone()),
            None => TerminalService::default(),
        };
        Ok(TerminalInput {
            service: Arc::new(service),
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(&self, ctx: Context, input: &TerminalInput) -> Result<(), Self::ApplyError> {
        // The contract seam, and nothing else: command plugins resolve
        // THIS (audit V-12), so another engine behind the same seam
        // swaps in without touching them.
        let executor = prax_contract::terminal::TerminalExecutorService {
            executor: Arc::new(ConcreteTerminalExecutor {
                engine: Arc::clone(&input.service),
            }),
        };
        let _contract_slot = ctx
            .provide(Arc::new(executor))
            .map_err(|error| TerminalPluginError(error.to_string()))?;
        // The tracked background-task registry, published beside the
        // executor under its own seam: builtin/run backgrounds through
        // it, builtin/task_output reads and stops tasks through it.
        // Consumers resolve the slot OPTIONALLY — a stack without this
        // publication (the bwrap terminal composition, an alternative
        // engine) simply has no background execution, and the tools
        // say so instead of failing the boot.
        let background = prax_contract::background::BackgroundRegistrySlot {
            registry: Arc::new(crate::background::BackgroundTaskRegistry::new(Arc::clone(
                &input.service,
            ))),
        };
        let _background_slot = ctx
            .provide(Arc::new(background))
            .map_err(|error| TerminalPluginError(error.to_string()))?;
        Ok(())
    }
}
