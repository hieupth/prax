//! prax-subagent-in-process — children run on the shared `ReAct` driver.
//!
//! # What this crate is
//!
//! The `ChildExecutor` implementation that runs each child **in this
//! process** on the same durable driver as the parent: the child gets
//! its own session (fresh — a fork copies only a committed prefix, it
//! never shares mutable state with the parent), its own turn, its own
//! tool dispatch. When the child's turn settles, its final text becomes
//! the activation outcome.
//!
//! # How it runs
//!
//! `InProcessExecutor::run(job)` creates the child's session in the
//! store, drives `ReactDriver::run_turn` on it to completion (the
//! driver's own durability rules apply — crash-resume, run-keeper,
//! single writer), and maps the report to a `ChildOutcome`. A driver
//! error maps to `SubagentStop::Error` — an infrastructure fault would
//! panic here, but a model/turn failure is an honest child-level
//! terminal, never a rejected promise. A flipped activation token (the
//! parent interrupted) settles `SubagentStop::Aborted` before any child
//! turn starts; observing the token mid-turn lands with RT-4.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-subagent-in-process
//! cargo clippy -p prax-subagent-in-process --all-targets -- -D warnings
//! ```

use crate::manager::{ActivationJob, ChildOutcome};
use crate::subagents::ChildExecutor;
use prax_contract::orchestration::SubagentStop;
use prax_contract::session::SessionStore;
use prax_contract::session::{AgentId, now_millis};

/// The in-process child executor over the shared driver — consumed as
/// the CONTRACT `ChildTurnRunner` seam, never the agent-loop plugin's
/// concrete type (audit V-09).
pub struct InProcessExecutor {
    sessions: std::sync::Arc<dyn SessionStore>,
    runner: std::sync::Arc<dyn prax_contract::orchestration::ChildTurnRunner>,
}

impl std::fmt::Debug for InProcessExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessExecutor").finish_non_exhaustive()
    }
}

impl InProcessExecutor {
    /// Build over the shared session store and the child-turn seam.
    #[must_use]
    pub fn new(
        sessions: std::sync::Arc<dyn SessionStore>,
        runner: std::sync::Arc<dyn prax_contract::orchestration::ChildTurnRunner>,
    ) -> Self {
        Self { sessions, runner }
    }
}

impl ChildExecutor for InProcessExecutor {
    fn run(&self, job: ActivationJob) -> ChildOutcome {
        // A flipped token is a delivered interrupt: settle aborted
        // instead of driving a doomed turn. Mid-turn observation of the
        // token lands with RT-4.
        if job.cancellation.is_cancelled() {
            return ChildOutcome {
                activation: job.activation,
                stop: SubagentStop::Aborted,
                output: "interrupted before the child turn started".to_owned(),
            };
        }
        // The child's own session, parented to the caller's for lineage —
        // materialized EXACTLY as the manager ledgered it. The durable
        // subagent/activated event names this id before the child runs,
        // so crash recovery can reconnect the child log to its
        // activation; minting a different one left the ledger pointing
        // at a session that never existed.
        let child_session = match self.sessions.create_with_id(
            job.child_session,
            Some(job.request.parent_session),
            now_millis(),
        ) {
            Ok(handle) => handle,
            Err(error) => {
                return ChildOutcome {
                    activation: job.activation,
                    stop: SubagentStop::Error,
                    output: format!("cannot create child session: {error}"),
                };
            }
        };
        let child_agent = AgentId(job.child.0);
        // Drive the child's turn to its terminal on the shared driver.
        // The driver is sync-driven under the hood here (a blocking
        // bridge); a full async bridge lands with the workflow engine.
        match self
            .runner
            .run_child_turn(child_agent, &child_session.id(), &job.request.task)
        {
            Ok(report) => ChildOutcome {
                activation: job.activation,
                stop: if report.hit_step_limit {
                    SubagentStop::MaxTokens
                } else {
                    SubagentStop::Completed
                },
                output: report.final_text,
            },
            Err(error) => ChildOutcome {
                activation: job.activation,
                stop: SubagentStop::Error,
                output: error,
            },
        }
    }
}
