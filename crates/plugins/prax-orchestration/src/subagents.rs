//! The child-execution seam: how a child actually runs.
//!
//! # What this crate is
//!
//! [`ChildExecutor`] is the seam between the subagent manager and the
//! child runner: the manager validates, reserves, and ledgers; the
//! executor takes the prepared [`crate::manager::ActivationJob`] and
//! drives the child to its one terminal (infrastructure faults reject
//! the promise; child-level failures are honest terminals). The shipped
//! implementation runs children in-process (`in_process`); tests script
//! this trait.
//!
//! There is no plugin here: `prax/subagent-manager` is published by
//! `plugin` — exactly one manager instance, exactly one publisher on
//! the contract slot.

/// The execution seam: how a child actually runs. The in-process
/// provider implements this over the shared `ReAct` driver; tests script
/// it.
pub trait ChildExecutor: Send + Sync {
    /// Run one child to its terminal settlement. Never rejects on
    /// child-level failure — infrastructure faults only. The job's
    /// `cancellation` token is the interrupt seam: the manager flips it
    /// via `SubagentManagerService::interrupt`, and the settle path
    /// records `SubagentStop::Interrupted` for a flipped token whatever
    /// this run reports (executors observe it at entry today; mid-turn
    /// observation lands with RT-4).
    fn run(&self, job: crate::manager::ActivationJob) -> crate::manager::ChildOutcome;
}
