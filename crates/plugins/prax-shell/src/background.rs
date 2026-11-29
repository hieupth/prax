//! The tracked background-task registry, beside the terminal engine.
//!
//! Long-running commands (dev servers, watchers) are everyday agent
//! usage: `builtin/run` with `run_in_background` starts a task here and
//! gets its id immediately, `builtin/task_output` reads the bounded
//! output tail and stops the group on demand. A task spawns through the
//! SAME engine path as a foreground command — the agent's shell context,
//! one session per task (the leader is group and session leader),
//! bounded output — but its lifetime is the registry's, not its
//! spawning call's: no timeout applies, the task survives every call,
//! and the whole task process tree (a detached escapee included) dies
//! at [`kill`](BackgroundTaskRegistry::kill) or when the registry
//! itself is dropped (prax exit) — every recorded task session swept
//! then, finished tasks included.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prax_contract::background::{
    BackgroundRegistry, BackgroundSpawnFailure, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use prax_contract::session::AgentId;

use crate::terminal::{
    OUTPUT_BOUND_BYTES, SpawnInFlight, TerminalService, drain_available, kill_process_tree_by_pid,
    kill_recorded_leaders, process_starttime, register_leader_session, set_stdout_nonblocking,
    spawn_shell, unregister_leader_session, wrapper_preamble,
};

/// How many tasks (running or finished) the registry holds at once.
/// Spawning beyond the cap evicts the OLDEST finished task; only when
/// every held task is still running does the spawn refuse — a finished
/// task's tail is disposable, a running one is not.
pub const TASK_CAP: usize = 32;

/// Poll cadence of a task's reaper thread — the same tick the
/// foreground engine waits with.
const REAP_POLL: Duration = Duration::from_millis(5);

/// One registered task: who owns it, the group-leader pid (the kill
/// handle; the reaper thread owns the `Child` itself), the leader's
/// /proc start time recorded at spawn (the identity every kill
/// re-verifies — a leader reaped by the reaper thread mid-race, or a
/// recycled pid, can neither take the group kill nor poison a session
/// attribution), and the shared state the reaper updates.
struct TaskEntry {
    owner: String,
    pid: u32,
    start_time: Option<u64>,
    state: Mutex<TaskState>,
}

/// The per-task shared state: the observed status and the bounded
/// output tail (the last bytes, a ring in effect — old bytes are
/// dropped as new ones arrive).
struct TaskState {
    status: BackgroundTaskStatus,
    tail: Vec<u8>,
    overflowed: bool,
}

impl TaskState {
    fn running() -> Self {
        Self {
            status: BackgroundTaskStatus::Running,
            tail: Vec::new(),
            overflowed: false,
        }
    }
}

/// The tracked background-task registry. Implements the contract
/// [`BackgroundRegistry`] seam; the terminal plugin publishes it beside
/// the terminal-executor slot, and consumers resolve the slot — never
/// this type.
pub struct BackgroundTaskRegistry {
    engine: Arc<TerminalService>,
    tasks: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    /// Monotonic task ids; the [`BTreeMap`] keyed by them iterates in
    /// insertion order, which is exactly the eviction order.
    next_id: u64,
    tasks: BTreeMap<u64, Arc<TaskEntry>>,
}

impl std::fmt::Debug for BackgroundTaskRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundTaskRegistry")
            .field("task_cap", &TASK_CAP)
            .finish_non_exhaustive()
    }
}

impl BackgroundTaskRegistry {
    /// A registry over the terminal engine's context: tasks start where
    /// and with what the agent's foreground shell carries.
    #[must_use]
    pub fn new(engine: Arc<TerminalService>) -> Self {
        Self {
            engine,
            tasks: Mutex::new(RegistryState::default()),
        }
    }

    /// The owned entry for `task_id`, or `None` — a foreign task is
    /// indistinguishable from a nonexistent one, so neither status nor
    /// existence leaks across agents.
    fn lookup(&self, agent: &AgentId, task_id: &str) -> Option<Arc<TaskEntry>> {
        let number = task_number(task_id)?;
        let state = self
            .tasks
            .lock()
            .expect("background registry lock poisoned");
        let entry = state.tasks.get(&number)?;
        (entry.owner == agent.0.to_string()).then(|| Arc::clone(entry))
    }
}

impl BackgroundTaskRegistry {
    /// The drop sweep, callable early: prax sweeps EVERY task's tree —
    /// the approved bound-effect decision (no task outlives its
    /// registry with no kill path), regardless of status: a COMPLETED
    /// task's detached descendant must not outlive prax just because
    /// its leader exited first. While the registry holds the task, no
    /// other stack's sweep may take it, so this sweep — after which
    /// every claim is released — is the guaranteed kill path for
    /// everything still held. One batched pass over /proc for the whole
    /// registry; the recorded start times make a reaped or recycled
    /// leader's pid harmless. Best-effort — a poisoned lock at teardown
    /// means the reaper threads are the last writers; release never
    /// panics.
    ///
    /// The boot's shutdown list runs this at the ordered teardown
    /// point; the `Drop` runs the same sweep again over a registry
    /// whose task entries remain (already marked `Killed`).
    pub fn release(&self) {
        let Ok(state) = self.tasks.lock() else {
            return;
        };
        let mut leaders = Vec::new();
        for entry in state.tasks.values() {
            if let Ok(mut task) = entry.state.lock()
                && task.status == BackgroundTaskStatus::Running
            {
                task.status = BackgroundTaskStatus::Killed;
            }
            leaders.push((entry.pid, entry.start_time));
        }
        kill_recorded_leaders(&leaders);
        for entry in state.tasks.values() {
            unregister_leader_session(entry.pid);
        }
    }
}

impl Drop for BackgroundTaskRegistry {
    fn drop(&mut self) {
        self.release();
    }
}

/// The task number out of an id (`bg-3` → 3); `None` for anything else.
fn task_number(task_id: &str) -> Option<u64> {
    task_id.strip_prefix("bg-")?.parse().ok()
}

/// The task's bounded tail as text, flagging a drop the way the
/// foreground engine does — silence would leave the model believing it
/// saw all the output.
fn tail_text(state: &TaskState) -> String {
    let mut text = String::from_utf8_lossy(&state.tail).into_owned();
    if state.overflowed {
        text.push_str("\n[prax] output truncated");
    }
    text
}

/// One task's reaper thread: drain stdout into the bounded tail and
/// reap the child at its natural exit. The group is NOT killed on any
/// path here — surviving its spawning call is the whole point of a
/// task; `kill` and the registry's drop are the kill paths. The entry
/// is borrowed: the spawning closure keeps its `Arc` alive for the
/// thread's whole life.
fn reap(entry: &TaskEntry, mut child: std::process::Child) {
    set_stdout_nonblocking(&mut child);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The process is done; one final drain picks up
                // whatever landed after the last poll.
                let mut state = entry.state.lock().expect("task state lock poisoned");
                {
                    let TaskState {
                        tail, overflowed, ..
                    } = &mut *state;
                    drain_available(&mut child, tail, OUTPUT_BOUND_BYTES, overflowed);
                }
                if state.status == BackgroundTaskStatus::Running {
                    state.status = BackgroundTaskStatus::Completed {
                        exit_code: status.code(),
                    };
                }
                drop(state);
                // The leader's session STAYS claimed here: the registry
                // still holds the task (finished tasks included), so its
                // detached descendant must not be adopted by another
                // stack's kill pass mid-window. The claim is released
                // where the task itself leaves the registry — at kill,
                // at eviction, and at the registry's release, each after
                // its own sweep.
                return;
            }
            Ok(None) => {}
            Err(_) => {
                // The wait itself failed: the exit code is unknowable.
                // Record the honest completion-without-status rather
                // than reporting Running forever.
                let mut state = entry.state.lock().expect("task state lock poisoned");
                if state.status == BackgroundTaskStatus::Running {
                    state.status = BackgroundTaskStatus::Completed { exit_code: None };
                }
                drop(state);
                return;
            }
        }
        {
            let mut state = entry.state.lock().expect("task state lock poisoned");
            let TaskState {
                tail, overflowed, ..
            } = &mut *state;
            drain_available(&mut child, tail, OUTPUT_BOUND_BYTES, overflowed);
        }
        std::thread::sleep(REAP_POLL);
    }
}

impl BackgroundRegistry for BackgroundTaskRegistry {
    fn spawn(&self, agent: &AgentId, command: &str) -> Result<String, BackgroundSpawnFailure> {
        // Reserve the id (and evict, at the cap) under the registry
        // lock; the spawn itself happens outside it. Lock order is
        // registry → task everywhere; the reaper threads take only
        // task locks, so nothing can cycle.
        let id = {
            let mut state = self
                .tasks
                .lock()
                .expect("background registry lock poisoned");
            if state.tasks.len() >= TASK_CAP {
                let oldest_finished = state
                    .tasks
                    .iter()
                    .find(|(_, entry)| {
                        entry.state.lock().expect("task state lock poisoned").status
                            != BackgroundTaskStatus::Running
                    })
                    .map(|(id, entry)| (*id, entry.pid));
                match oldest_finished {
                    Some((oldest, oldest_pid)) => {
                        state.tasks.remove(&oldest);
                        // The evicted task leaves the registry: its
                        // session's claim goes with it. The entry is
                        // finished, so any detached descendant it leaves
                        // behind falls to the janitor rule from here on.
                        unregister_leader_session(oldest_pid);
                    }
                    None => return Err(BackgroundSpawnFailure::Full(TASK_CAP)),
                }
            }
            state.next_id += 1;
            state.next_id
        };
        let task_id = format!("bg-{id}");

        // The SAME engine path as a foreground command: the agent's
        // context, one process group per task, bounded stdout. The
        // wrapper carries NO state capture — a task never writes the
        // tracked shell state back (its completion is out of band, and
        // adopting it would race whatever the foreground runs next).
        let (cwd, env, removes) = self.engine.background_context(agent);
        let mut script = wrapper_preamble(&env);
        script.push_str(command);
        // A trailing newline keeps an `&`-terminated command syntactically
        // valid (the same attack the foreground wrapper closes).
        script.push('\n');
        // The spawn gate is held until the leader's registration lands —
        // the same fork-before-book race the foreground run closes.
        let (child, start_time) = {
            let _in_flight = SpawnInFlight::begin();
            let child = spawn_shell(&script, &cwd, &env, &removes)
                .map_err(|error| BackgroundSpawnFailure::Spawn(error.to_string()))?;
            let start_time = process_starttime(child.id());
            // The booking (unlike the gate) must outlive this call: the
            // task's session stays exempt from other kills' adoption
            // rule while the registry holds the task — finished tasks
            // included — and the claim is released where the task leaves
            // the registry: at kill, at eviction, or at release.
            register_leader_session(child.id());
            (child, start_time)
        };
        let entry = Arc::new(TaskEntry {
            owner: agent.0.to_string(),
            pid: child.id(),
            start_time,
            state: Mutex::new(TaskState::running()),
        });
        self.tasks
            .lock()
            .expect("background registry lock poisoned")
            .tasks
            .insert(id, Arc::clone(&entry));
        // A plain `std::thread` is right here, not a runtime handle:
        // the engine is synchronous, and the reaper's whole job is a
        // 5 ms poll loop with a bounded drain.
        let _ = std::thread::Builder::new()
            .name(format!("prax-bg-{task_id}"))
            .spawn(move || reap(&entry, child));
        Ok(task_id)
    }

    fn snapshot(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
        let entry = self.lookup(agent, task_id)?;
        let state = entry.state.lock().expect("task state lock poisoned");
        Some(BackgroundTaskSnapshot {
            task_id: task_id.to_owned(),
            status: state.status,
            output: tail_text(&state),
        })
    }

    fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
        let entry = self.lookup(agent, task_id)?;
        let mut state = entry.state.lock().expect("task state lock poisoned");
        // The kill decision and the status flip happen under ONE lock:
        // if the state says Running, the reaper has not flipped the
        // status yet. The recorded start time covers the residual race
        // (the reaper reaps before it flips): the group kill
        // re-verifies the leader's identity and skips when its pid is
        // already gone or recycled, so the signal can never hit a
        // stranger. A task that finished first keeps its finished
        // snapshot — the kill is a no-op, never a lie.
        if state.status == BackgroundTaskStatus::Running {
            state.status = BackgroundTaskStatus::Killed;
            kill_process_tree_by_pid(entry.pid, entry.start_time);
            unregister_leader_session(entry.pid);
        }
        Some(BackgroundTaskSnapshot {
            task_id: task_id.to_owned(),
            status: state.status,
            output: tail_text(&state),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_number_parses_only_the_registrys_ids() {
        assert_eq!(task_number("bg-1"), Some(1));
        assert_eq!(task_number("bg-42"), Some(42));
        assert_eq!(task_number("bg-0"), Some(0));
        assert_eq!(task_number("bg-not-a-number"), None);
        assert_eq!(task_number("bg-"), None);
        assert_eq!(task_number("1"), None);
        assert_eq!(task_number("../etc/passwd"), None);
        assert_eq!(task_number("bg-1 extra"), None);
    }

    #[test]
    fn the_tail_text_flags_a_drop_once() {
        let mut plain = TaskState::running();
        plain.tail = b"done".to_vec();
        assert_eq!(tail_text(&plain), "done");
        let mut dropped = TaskState::running();
        dropped.tail = b"tail".to_vec();
        dropped.overflowed = true;
        let text = tail_text(&dropped);
        assert!(
            text.contains("[prax] output truncated"),
            "the drop is flagged: {text}"
        );
    }
}
