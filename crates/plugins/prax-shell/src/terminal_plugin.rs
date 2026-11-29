//! prax-terminal-linux — per-agent persistent bash contexts.
//!
//! # What this crate is
//!
//! The terminal engine: every agent gets its own shell context — working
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
//! The composition root adapts the engine onto the CONTRACT terminal
//! seam (`prax/terminal-executor`); command tools take the trait and
//! never learn this crate's concrete engine exists.
//!
//! # Reading order
//!
//! 1. `terminal` — `TerminalService::run`, `TerminalOutcome`
//! 2. this module — the contract adapter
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

use std::sync::Arc;

use crate::terminal::TerminalService;

/// The concrete engine wearing the contract seam: a thin
/// adapter that puts [`TerminalService`] behind the
/// `prax/terminal-executor` trait, translating the engine's outcome and
/// error kinds into the contract vocabulary. The composition root
/// builds this adapter; consumers only ever hold the trait object.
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
