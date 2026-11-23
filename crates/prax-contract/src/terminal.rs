//! The terminal-executor seam: one command inside an agent's shell
//! context, as the CONTRACT sees it (audit V-12).
//!
//! The concrete engine (persistent per-agent bash, process-group
//! timeouts, bounded output) lives in the shell plugin, not here.
//! Plugins that need to RUN commands consume THIS seam instead of
//! the shell's concrete service, so plugins never depend on plugins:
//! the shell publishes the slot over its engine, consumers resolve the
//! slot by `Service::NAME`, and neither side names the other.

use std::sync::Arc;
use std::time::Duration;

use crate::session::AgentId;
use crate::tool::CancellationToken;

/// What one command execution left behind. Only what a seam consumer may
/// observe: the working directory is the engine's private state (bash's
/// receipts need it; a seam consumer does not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalOutput {
    /// Combined stdout (and stderr) text, already bounded by the engine.
    pub output: String,
    /// The process exit status code, when it exited on its own (`None`
    /// means the timeout or a cancellation killed the process group).
    pub exit_code: Option<i32>,
    /// Whether the timeout killed the process group.
    pub timed_out: bool,
    /// Whether `output` was truncated at the engine's byte bound.
    pub truncated: bool,
    /// Whether a cancellation killed the process group mid-command.
    pub cancelled: bool,
}

/// Why a command could not run AT ALL. A command's own non-zero exit is
/// a successful execution (see [`TerminalOutput::exit_code`]) — these
/// are spawn-side failures only, mirroring the engine's error kinds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TerminalFailure {
    /// The command could not start.
    #[error("cannot start command: {0}")]
    Spawn(String),
    /// Waiting on the process failed.
    #[error("wait failed: {0}")]
    Wait(String),
}

/// The terminal-executor seam: run one command in an agent's context.
/// MINIMAL on purpose — the only call a seam consumer (aci/run) makes
/// today; anything more is the engine's own API, not the contract's.
pub trait TerminalExecutor: Send + Sync {
    /// Run `command` for `agent` within `timeout`, returning the bounded
    /// output and honest status flags.
    ///
    /// # Errors
    ///
    /// [`TerminalFailure::Spawn`] when the command cannot start;
    /// [`TerminalFailure::Wait`] when waiting on it fails.
    fn run(
        &self,
        agent: &AgentId,
        command: &str,
        timeout: Duration,
    ) -> Result<TerminalOutput, TerminalFailure>;

    /// Cancellation-aware path: run `command`, but abort it the moment
    /// `token` flips — the process group is killed where it stands and
    /// the outcome reports `cancelled`. A token already flipped before
    /// the spawn means the command never runs at all.
    ///
    /// The default honors that clause up front: a pre-flipped token
    /// returns the cancelled outcome without spawning. With a live
    /// token it delegates to [`TerminalExecutor::run`], so existing
    /// implementations keep compiling: their runs simply cannot observe
    /// a mid-flight flip and stay timeout-bounded only.
    ///
    /// # Errors
    ///
    /// [`TerminalFailure::Spawn`] when the command cannot start;
    /// [`TerminalFailure::Wait`] when waiting on it fails.
    fn run_cancellable(
        &self,
        agent: &AgentId,
        command: &str,
        timeout: Duration,
        token: &CancellationToken,
    ) -> Result<TerminalOutput, TerminalFailure> {
        if token.is_cancelled() {
            return Ok(TerminalOutput {
                output: String::new(),
                exit_code: None,
                timed_out: false,
                truncated: false,
                cancelled: true,
            });
        }
        self.run(agent, command, timeout)
    }
}

/// The publishable wrapper for a [`TerminalExecutor`] under the
/// `prax/terminal-executor` slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does — the pattern of
/// [`ApprovalDeciderService`](crate::approval::ApprovalDeciderService)).
/// The terminal plugin publishes it over its concrete engine; command
/// plugins consume it at their own apply, which runs later, so the
/// ordering holds without a process global.
pub struct TerminalExecutorService {
    /// The engine implementation.
    pub executor: Arc<dyn TerminalExecutor>,
}

impl std::fmt::Debug for TerminalExecutorService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalExecutorService")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for TerminalExecutorService {
    const NAME: &'static str =
        <crate::service::TerminalExecutorBridge as cordis_core::Service>::NAME;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal implementation that relies on the default
    /// `run_cancellable`: it records every `run` and never observes a
    /// token by itself.
    struct RunsAndIgnoresTokens {
        ran: std::sync::Mutex<Vec<String>>,
    }

    impl TerminalExecutor for RunsAndIgnoresTokens {
        fn run(
            &self,
            _agent: &AgentId,
            command: &str,
            _timeout: Duration,
        ) -> Result<TerminalOutput, TerminalFailure> {
            self.ran
                .lock()
                .expect("run log lock poisoned")
                .push(command.to_owned());
            Ok(TerminalOutput {
                output: "ran".to_owned(),
                exit_code: Some(0),
                timed_out: false,
                truncated: false,
                cancelled: false,
            })
        }
    }

    #[test]
    fn a_pre_flipped_token_through_the_default_never_runs_the_command() {
        let executor = RunsAndIgnoresTokens {
            ran: std::sync::Mutex::new(Vec::new()),
        };
        let token = CancellationToken::new();
        token.cancel();
        let outcome = executor
            .run_cancellable(
                &AgentId(uuid::Uuid::new_v4()),
                "sleep 30",
                Duration::from_secs(30),
                &token,
            )
            .expect("a pre-flipped token cancels without spawning");
        assert!(
            outcome.cancelled,
            "the default must report the pre-flip as a cancellation"
        );
        assert_eq!(outcome.exit_code, None, "nothing ran, so nothing exited");
        assert!(
            executor
                .ran
                .lock()
                .expect("run log lock poisoned")
                .is_empty(),
            "the default must not hand a pre-flipped token to run()"
        );
    }
}
