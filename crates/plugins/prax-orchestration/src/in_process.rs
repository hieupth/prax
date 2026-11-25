//! The in-process child executor — children run on the shared `ReAct`
//! driver.
//!
//! # What this module is
//!
//! Part of the `prax-orchestration` crate: the `ChildExecutor`
//! implementation that runs each child **in this process** on the same
//! durable driver as the parent. The child gets its own session (fresh
//! — a fork copies only a committed prefix, it never shares mutable
//! state with the parent), its own turn, its own tool dispatch. When
//! the child's turn settles, its final text becomes the activation
//! outcome.
//!
//! # How it runs
//!
//! `InProcessExecutor::run(job)` creates the child's session in the
//! store, drives the child turn through the `ChildTurnRunner` seam to
//! completion (the driver's own durability rules apply — crash-resume,
//! run-keeper, single writer), and settles the terminal from the
//! child's DURABLE turn-end, never from the report alone: a turn the
//! token budget cut off arrives as `Ok` with empty text and the
//! step-limit flag down — the exact shape of a natural stop that said
//! nothing — so only the ledgered turn-end reason separates "finished
//! quietly" from "cut off mid-work". A driver error maps to
//! `SubagentStop::Error` — an infrastructure fault would panic here,
//! but a model/turn failure is an honest child-level terminal, never a
//! rejected promise. A flipped activation token (the parent
//! interrupted) settles `SubagentStop::Interrupted` before any child
//! turn starts; observing the token mid-turn lands with RT-4.
//!
//! # Crash boundary
//!
//! The child's session id is materialized EXACTLY as the manager
//! ledgered it, so the durable `subagent/activated` event never points
//! at a session that does not exist. Nothing consumes that record
//! after a crash TODAY — the recovery pass that would reconnect an
//! orphaned child log to its activation is roadmap. The linkage is
//! kept honest so that pass can exist without a migration.
//!
//! # How to check this crate
//!
//! ```text
//! cargo test -p prax-orchestration
//! cargo clippy -p prax-orchestration --all-targets -- -D warnings
//! ```

use crate::manager::{ActivationJob, ChildOutcome};
use crate::subagents::ChildExecutor;
use prax_contract::orchestration::{ChildTurnReport, SubagentStop};
use prax_contract::session::{AgentId, now_millis};
use prax_contract::session::{
    DerivedSurface, SessionError, SessionEventData, SessionId, SessionStore, SurfaceOp,
    TurnEndReason,
};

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

/// The honest child terminal and the reason text that accompanies it,
/// read from the child's own durable `TurnEnd`.
fn honest_child_stop(
    sessions: &dyn SessionStore,
    child_session: &SessionId,
    report: &ChildTurnReport,
) -> (SubagentStop, String) {
    let turn_end = sessions
        .open(child_session)
        .ok()
        .map(|handle| handle.events(None))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::TurnEnd { reason, .. } => Some(reason),
            _ => None,
        })
        .next_back();
    let Some(reason) = turn_end else {
        // No readable turn end in the child log: the report's own
        // step-limit flag is all the evidence there is.
        return if report.hit_step_limit {
            (
                SubagentStop::MaxTokens,
                "the child turn ended on its step budget".to_owned(),
            )
        } else {
            (SubagentStop::Completed, String::new())
        };
    };
    match reason {
        TurnEndReason::Completed => (SubagentStop::Completed, String::new()),
        TurnEndReason::MaxTokens => (
            SubagentStop::MaxTokens,
            "the child turn ended on its token/step budget".to_owned(),
        ),
        TurnEndReason::Interrupted => (
            SubagentStop::Interrupted,
            "the child turn was interrupted".to_owned(),
        ),
        TurnEndReason::Error { failure } => (
            SubagentStop::Error,
            format!("the child turn failed: {}", failure.message),
        ),
        other => (
            SubagentStop::Error,
            format!("the child turn ended without completing: {other:?}"),
        ),
    }
}

/// Operator-facing note when a progress note cannot be ledgered: the
/// delegation still settles on the child's own terminal, but the lost
/// note warns on stderr instead of vanishing silently.
#[expect(
    clippy::print_stderr,
    reason = "a lost progress note must warn the operator, never vanish silently"
)]
fn note_failure(error: &SessionError) {
    eprintln!("child progress note could not be ledgered: {error}");
}

impl ChildExecutor for InProcessExecutor {
    fn run(&self, job: ActivationJob) -> ChildOutcome {
        // A flipped token is a delivered interrupt: settle Interrupted
        // instead of driving a doomed turn. Mid-turn observation of the
        // token lands with RT-4.
        if job.cancellation.is_cancelled() {
            return ChildOutcome {
                activation: job.activation,
                stop: SubagentStop::Interrupted,
                output: "interrupted before the child turn started".to_owned(),
            };
        }
        // The child's own session, parented to the caller's for lineage —
        // materialized EXACTLY as the manager ledgered it. The durable
        // subagent/activated event names this id before the child runs
        // (see the module's crash boundary: nothing consumes it after a
        // crash today); minting a different one would leave the ledger
        // pointing at a session that never existed.
        let parent = job.request.parent_session.clone();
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
        // Drive the child's turn to its terminal on the shared driver,
        // under the delegator's step budget — the budget travels with
        // the job, so a child can never take more steps than granted.
        // The driver is sync-driven under the hood here (a blocking
        // bridge); a full async bridge lands with the workflow engine.
        let limits = prax_contract::orchestration::ChildTurnLimits {
            max_steps: job.request.budget.max_steps,
            route: job.request.route,
            allowed_tools: job.request.allowed_tools,
        };
        // The child's progress reaches the PARENT ledger mid-delegation:
        // each compact note is a durable SystemMessage on the parent
        // session, written while the child turn runs. Best-effort — a
        // refused note warns and moves on, it never fails the
        // delegation (the child's own settlement is the truth).
        let notes = std::sync::Arc::clone(&self.sessions);
        let mut note_parent = move |note: String| match notes.open(&parent) {
            Ok(handle) => {
                let event = SessionEventData::SystemMessage {
                    message: note,
                    surface: DerivedSurface {
                        op: SurfaceOp::Append,
                    },
                };
                if let Err(failure) = handle.append(vec![event], now_millis()) {
                    note_failure(&failure);
                }
            }
            Err(failure) => note_failure(&failure),
        };
        match self.runner.run_child_turn_with_progress(
            child_agent,
            &child_session.id(),
            &job.request.task,
            limits,
            &mut note_parent,
        ) {
            Ok(report) => {
                let (stop, reason) =
                    honest_child_stop(self.sessions.as_ref(), &child_session.id(), &report);
                // Silence on a non-completed terminal is the lie this
                // executor exists to prevent: an empty text would read
                // as success to the parent. The true reason is carried
                // instead; a turn that genuinely completed with no
                // text stays as it ended.
                let output = if stop == SubagentStop::Completed || !report.final_text.is_empty() {
                    report.final_text
                } else {
                    format!("child turn produced no final answer: {reason}")
                };
                ChildOutcome {
                    activation: job.activation,
                    stop,
                    output,
                }
            }
            Err(error) => ChildOutcome {
                activation: job.activation,
                stop: SubagentStop::Error,
                output: error,
            },
        }
    }
}
