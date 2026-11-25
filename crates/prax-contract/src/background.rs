//! The background-registry seam: tracked long-running shell tasks, as
//! the CONTRACT sees them.
//!
//! `builtin/run` with `run_in_background` starts a command that outlives
//! its tool call and returns a task id immediately;
//! `builtin/task_output` reads the task's status and bounded output
//! tail and stops it on demand. The concrete registry — process groups,
//! a reaper per task, output tails, eviction, engine-lifetime kill —
//! lives in the shell plugin; the command tools consume THIS seam, so
//! plugins never depend on plugins (the
//! [`TerminalExecutor`](crate::terminal::TerminalExecutor) pattern, audit
//! V-12): the shell publishes the slot beside the terminal-executor one,
//! consumers resolve the slot by `Service::NAME`, and neither side names
//! the other.

use std::sync::Arc;

use crate::session::AgentId;

/// How one background task stands, as the seam may observe it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackgroundTaskStatus {
    /// The process group is still running.
    Running,
    /// The task exited on its own. `exit_code` is `None` when the
    /// process died without a status (a signal nobody here sent).
    Completed {
        /// The command's own exit code.
        exit_code: Option<i32>,
    },
    /// [`BackgroundRegistry::kill`] stopped the process group.
    Killed,
}

/// One background task's observable state: status plus the bounded
/// output tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskSnapshot {
    /// The task id the spawn returned (e.g. `bg-1`).
    pub task_id: String,
    /// Running, completed (with its exit code), or killed.
    pub status: BackgroundTaskStatus,
    /// The bounded tail (the last bytes) of combined stdout and stderr,
    /// with a truncation note appended when bytes were dropped.
    pub output: String,
}

/// Why a background task could not be STARTED. Reading and killing
/// cannot fail this way: an unknown or foreign task is `None`, and an
/// already-finished task kills as a no-op.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BackgroundSpawnFailure {
    /// The command could not start.
    #[error("cannot start background command: {0}")]
    Spawn(String),
    /// The registry holds its task cap and every held task is still
    /// running, so nothing could be evicted.
    #[error("background task registry is full ({0} tasks, none completed to evict)")]
    Full(usize),
}

/// The background-registry seam: start a long-running command that
/// outlives its tool call, then read or stop it. MINIMAL on purpose —
/// the three verbs the built-in tools use; the task bookkeeping is the
/// engine's own API, not the contract's.
pub trait BackgroundRegistry: Send + Sync {
    /// Spawn `command` for `agent` as a background task: it runs in the
    /// agent's shell context (working directory and tracked exports) in
    /// its own process group, with output captured into a bounded tail.
    /// Returns the task id immediately — no timeout applies to a
    /// background task; it lives for the engine's lifetime unless
    /// killed, and it never writes tracked shell state back (its
    /// completion is out of band and adopting it would race the
    /// foreground shell).
    ///
    /// # Errors
    ///
    /// [`BackgroundSpawnFailure::Spawn`] when the command cannot start;
    /// [`BackgroundSpawnFailure::Full`] when the registry holds its cap
    /// of tasks and none is completed to evict.
    fn spawn(&self, agent: &AgentId, command: &str) -> Result<String, BackgroundSpawnFailure>;

    /// The task's current snapshot, for a task this agent owns. `None`
    /// when the id is unknown — including another agent's task, which
    /// must be indistinguishable from a nonexistent one.
    fn snapshot(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot>;

    /// Stop the task's whole process group and return its snapshot.
    /// Idempotent: an already-finished task kills as a no-op and its
    /// finished snapshot comes back unchanged; `None` when the id is
    /// unknown or not this agent's.
    fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot>;
}

/// The publishable wrapper for a [`BackgroundRegistry`] under the
/// `prax/background-registry` slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does — the pattern of
/// [`TerminalExecutorService`](crate::terminal::TerminalExecutorService)).
/// The shell plugin publishes it beside the terminal-executor slot;
/// consumers resolve it OPTIONALLY — a stack without this publication
/// (the bwrap terminal composition, an alternative engine) simply has
/// no background execution, and the tools say so rather than fail.
pub struct BackgroundRegistrySlot {
    /// The registry implementation.
    pub registry: Arc<dyn BackgroundRegistry>,
}

impl std::fmt::Debug for BackgroundRegistrySlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundRegistrySlot")
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for BackgroundRegistrySlot {
    const NAME: &'static str =
        <crate::service::BackgroundRegistryBridge as cordis_core::Service>::NAME;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake registry: enough trait implementation to pin that the
    /// consumer-facing surface is exactly the three verbs, over plain
    /// state a test can read back.
    #[derive(Default)]
    struct FakeRegistry;

    impl BackgroundRegistry for FakeRegistry {
        fn spawn(&self, _agent: &AgentId, command: &str) -> Result<String, BackgroundSpawnFailure> {
            if command == "refuse" {
                return Err(BackgroundSpawnFailure::Full(32));
            }
            Ok("bg-1".to_owned())
        }

        fn snapshot(&self, _agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
            (task_id == "bg-1").then(|| BackgroundTaskSnapshot {
                task_id: task_id.to_owned(),
                status: BackgroundTaskStatus::Completed { exit_code: Some(0) },
                output: "done".to_owned(),
            })
        }

        fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
            self.snapshot(agent, task_id)
        }
    }

    #[test]
    fn the_slot_carries_the_seam_name() {
        assert_eq!(
            <BackgroundRegistrySlot as cordis_core::Service>::NAME,
            <crate::service::BackgroundRegistryBridge as cordis_core::Service>::NAME,
            "the slot publishes under the seam's rendezvous name"
        );
    }

    #[test]
    fn the_three_verbs_are_the_whole_consumer_surface() {
        let registry: Arc<dyn BackgroundRegistry> = Arc::new(FakeRegistry);
        let agent = AgentId(uuid::Uuid::new_v4());
        let task_id = registry.spawn(&agent, "sleep 5").expect("the fake spawns");
        assert_eq!(task_id, "bg-1");
        let snapshot = registry
            .snapshot(&agent, &task_id)
            .expect("the fake tracks the task");
        assert_eq!(
            snapshot.status,
            BackgroundTaskStatus::Completed { exit_code: Some(0) },
            "the snapshot carries status and exit code"
        );
        assert!(registry.kill(&agent, &task_id).is_some());
        assert!(
            registry.snapshot(&agent, "bg-99").is_none(),
            "an unknown task id is None, not an error"
        );
        assert!(
            matches!(
                registry.spawn(&agent, "refuse"),
                Err(BackgroundSpawnFailure::Full(32))
            ),
            "the spawn failure names the registry's own reason"
        );
    }
}
