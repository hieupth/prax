//! The terminal engine: per-agent persistent bash state, bounded output,
//! process-tree reaping, and a private, atomically published state file.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, Uid};

use prax_contract::session::AgentId;
use prax_contract::tool::CancellationToken;

/// One command execution's observable outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalOutcome {
    /// Combined stdout (and stderr) text, truncated to the bound with
    /// `truncated` set.
    pub output: String,
    /// The process exit status code, when it exited on its own.
    pub exit_code: Option<i32>,
    /// Whether the timeout killed the process group.
    pub timed_out: bool,
    /// Whether `output` was truncated at the byte bound.
    pub truncated: bool,
    /// Whether a cancellation killed the process group mid-command.
    pub cancelled: bool,
    /// The agent's working directory after this command.
    pub cwd: String,
}

/// Failure of a terminal operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TerminalError {
    /// The command could not start.
    #[error("cannot start command: {0}")]
    Spawn(String),
    /// Waiting on the process failed.
    #[error("wait failed: {0}")]
    Wait(String),
    /// The private shell-state directory failed its safety checks (live-
    /// probed F1: the engine refuses to RUN anything rather than adopt
    /// state out of a directory it cannot trust).
    #[error("shell state directory unusable: {0}")]
    StateDir(String),
}

/// Output is capped at this many bytes per command (token discipline for
/// the model context).
pub const OUTPUT_BOUND_BYTES: usize = 256 * 1024;

/// The terminal engine (published behind `prax/terminal-executor`): one persistent bash context
/// per agent — the working directory and environment changes (exports
/// AND unsets) survive across commands; each command runs as the leader
/// of its own SESSION (pid == pgid == sid) so a timeout or a
/// cancellation reaps the whole tree.
///
/// # Backgrounded jobs do NOT survive their command
///
/// The whole DESCENDANT TREE is reaped on EVERY exit path — timeout,
/// cancellation, or a clean exit. A group kill alone cannot reach a
/// detached job, so every kill path kills the TREE by three
/// attributions over one /proc snapshot:
///
/// 1. PPID CHAIN — every process whose ancestry reaches the command's
///    leader (`setsid` changes session and group, never the parent).
/// 2. SESSION — the leader calls `setsid(2)` before exec, so every
///    descendant that never calls `setsid` itself stays in the leader's
///    session for its whole life, WHEREVER it is reparented: `set -m`
///    job control (new group, same session), `nohup`, `disown`,
///    `( ... ) &` subshells. Anything carrying the leader's session id
///    dies with the command.
/// 3. ADOPTION — prax is a child subreaper (`PR_SET_CHILD_SUBREAPER`,
///    set once at engine construction: a documented, process-wide side
///    effect), so a command orphan whose ancestry died reparents to
///    prax instead of to init, where it would be unreachable. A prax
///    child whose session is neither prax's own (where every plain fork
///    of prax lives — MCP servers, hooks) nor the session of a LIVE
///    command leader (leaders register their pid process-wide for the
///    command's lifetime; session ids equal leader pids by
///    construction) is an escapee of some command and dies at the next
///    kill pass — this is what catches the worker whose `setsid`-ed
///    parent already exited.
///
///    The design assumes one engine per process: the live-leader book
///    and the orphan sweep are process-wide.
///
/// Every individual signal is verified against the target's /proc start
/// time first, so a pid recycled between the snapshot and the kill
/// receives nothing; and everything a pass kills it also REAPS (each
/// recorded pid waited bounded, never a blanket `waitpid(-1)` — that
/// would steal the exit statuses of prax's legitimate children), so a
/// killed escapee never lingers as a zombie.
///
/// Approved bound-effect decision: a `yes > /dev/null &` behind an
/// exiting leader must not spin CPU forever with no kill path. A job
/// meant to outlive a command belongs in a supervisor, not a bare `&`
/// inside this shell.
///
/// # The honest residual
///
/// A descendant that calls `setsid` itself, whose entire ancestry above
/// it is dead before the first snapshot, AND whose reparenting never
/// lands on prax (its nearest subreaper ancestor is some other process,
/// or init when `PR_SET_CHILD_SUBREAPER` failed on an ancient kernel)
/// is unreachable — no /proc attribution can name it. Everything short
/// of that — a bare `&`, `set -m`, `nohup`, `disown`, a nested `setsid`
/// with living ancestry, a double-forked daemon reparented to prax —
/// dies with its command.
///
/// # The state file's threat model (honest boundary)
///
/// The wrapper publishes each command's end-of-command state (cwd, env
/// delta, rc) into a per-process directory created with `mkdir(0700)`
/// under `$XDG_RUNTIME_DIR` (when that is a directory owned by this
/// effective uid) or the temp dir, named with this pid plus an
/// unguessable random suffix, and VERIFIED before use: a real directory
/// (not a symlink), owned by this uid, with no group/other bits —
/// otherwise the engine fails closed with [`TerminalError::StateDir`]
/// (live-probed F1: a fixed name in shared /tmp could be pre-planted by
/// another user, and the 0700 pin silently no-oped). That is the
/// guarantee against OTHER LOCAL USERS.
///
/// What is NOT guaranteed, deliberately: authentication of the state
/// file against a same-uid process the command itself spawned. Such a
/// descendant already holds the operator's privileges — it can ptrace
/// the shell, read its memory, or write anything it likes — so no
/// in-band scheme can authenticate the writer, a nonce included (a
/// descendant inherits the environment and can read its ancestors'
/// cmdlines). Instead the window is closed practically: the record is
/// staged to a `.tmp` sibling and published with `mv -f` (a reader
/// never observes a half-written record, and adoption refuses any
/// record without the complete line set), and an escaping descendant
/// is killed with its tree when the command ends.
///
/// # `[prax]` notes are NOT authenticated
///
/// The notes appended to the model-visible output (`[prax] killed by
/// timeout`, `[prax] note: ...`) travel in band. A command can print a
/// lookalike line and nothing out of band distinguishes them — treat
/// note lines as advisory context, never as an engine-authenticated
/// fact.
pub struct TerminalService {
    agents: Mutex<BTreeMap<String, AgentShell>>,
    output_bound: usize,
    /// Where a fresh agent context starts; `None` means `$HOME` (the
    /// historical default).
    default_cwd: Option<PathBuf>,
    /// This service's private state directory, created (sweep, mkdir
    /// 0700, verify) once on first use. An Err is cached too: a
    /// directory that failed verification fails EVERY run, not just
    /// the first.
    state_dir: OnceLock<Result<PathBuf, String>>,
    /// Test injection: parent + fixed leaf for the state directory, so
    /// the hostile-directory refusal paths are exercisable without
    /// guessing the random production leaf.
    #[cfg(test)]
    test_state_dir: Option<(PathBuf, String)>,
}

/// One agent's persistent bash context.
///
/// The tracked environment is a DELTA over the operator environment the
/// wrapper inherits at spawn (RT-2): every command runs with
/// `operator env − removes, then + env`. The two tracked sets are kept
/// disjoint — a re-set key leaves `removes`, an unset key leaves `env`
/// — so where both could speak about a key, `env` wins.
#[derive(Debug, Clone)]
struct AgentShell {
    cwd: String,
    /// Tracked exports: values re-exported on top of the operator
    /// environment at every spawn.
    env: BTreeMap<String, String>,
    /// Tracked removals: operator-environment keys the agent unset
    /// away, stripped at every spawn. Without this, the delta captured
    /// the unset faithfully but the next spawn re-inherited the key and
    /// it silently reappeared (round-4 fix).
    removes: BTreeSet<String>,
    // Red-team RT-1 (critical): sentinels on STDOUT interleaved with
    // backgrounded children's output and poisoned the adopted cwd
    // (one `echo x &` bricked the shell forever). State travels
    // through a private FILE the script redirects into — stdout is
    // 100% the model's, nothing to interleave. The per-command file
    // path is derived at run time from the service's verified private
    // state directory, never stored on the agent.
}

impl std::fmt::Debug for TerminalService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalService")
            .field("output_bound", &self.output_bound)
            .finish_non_exhaustive()
    }
}

impl Default for TerminalService {
    fn default() -> Self {
        Self::new(OUTPUT_BOUND_BYTES)
    }
}

impl TerminalService {
    /// Release this service's own private state directory — best
    /// effort, and the `Drop` body, callable early: the boot's shutdown
    /// list runs it at the ordered teardown point instead of waiting
    /// for an unpredictable drop. A cached `Err` created nothing, so
    /// there is nothing to remove there.
    pub fn release(&self) {
        if let Some(Ok(dir)) = self.state_dir.get() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for TerminalService {
    fn drop(&mut self) {
        self.release();
    }
}

impl TerminalService {
    /// A terminal engine capping output at `output_bound` bytes.
    #[must_use]
    pub fn new(output_bound: usize) -> Self {
        // The subreaper flag must be set BEFORE the first command can
        // ever spawn an escapee: an escapee whose leader dies before
        // the flag exists reparents to init (or to some other
        // process's subreaper), erasing the ancestry the tree kill
        // attributes by.
        ensure_child_subreaper();
        Self {
            agents: Mutex::new(BTreeMap::new()),
            output_bound,
            default_cwd: None,
            state_dir: OnceLock::new(),
            #[cfg(test)]
            test_state_dir: None,
        }
    }

    /// Like [`new`](Self::new) with the default output bound, but every
    /// fresh agent context starts in `default_cwd` instead of `$HOME` —
    /// the workspace baseline a coding agent expects.
    #[must_use]
    pub fn with_default_cwd(default_cwd: impl Into<PathBuf>) -> Self {
        ensure_child_subreaper();
        Self {
            agents: Mutex::new(BTreeMap::new()),
            output_bound: OUTPUT_BOUND_BYTES,
            default_cwd: Some(default_cwd.into()),
            state_dir: OnceLock::new(),
            #[cfg(test)]
            test_state_dir: None,
        }
    }

    /// Test-only: a service whose private state directory is created
    /// under `parent` with the FIXED name `leaf`, so tests can plant a
    /// hostile directory there first and watch the engine refuse it.
    #[cfg(test)]
    fn with_state_dir_for_test(parent: impl Into<PathBuf>, leaf: impl Into<String>) -> Self {
        ensure_child_subreaper();
        Self {
            agents: Mutex::new(BTreeMap::new()),
            output_bound: OUTPUT_BOUND_BYTES,
            default_cwd: None,
            state_dir: OnceLock::new(),
            test_state_dir: Some((parent.into(), leaf.into())),
        }
    }

    /// The cwd a not-yet-seen agent starts in.
    fn initial_cwd(&self) -> String {
        match &self.default_cwd {
            Some(cwd) => cwd.to_string_lossy().into_owned(),
            None => Self::home_default(),
        }
    }

    /// The agent's current working directory (or the configured initial
    /// default for an agent not seen yet — the same directory its first
    /// command would start in, never a different fallback).
    ///
    /// # Panics
    ///
    /// Panics if the lock is poisoned.
    #[must_use]
    pub fn cwd(&self, agent: &AgentId) -> String {
        self.agents
            .lock()
            .expect("terminal lock poisoned")
            .get(&agent.0.to_string())
            .map_or_else(|| self.initial_cwd(), |shell| shell.cwd.clone())
    }

    /// Set an environment variable for the agent's shell context.
    ///
    /// # Panics
    ///
    /// Panics if the lock is poisoned.
    pub fn set_env(&self, agent: &AgentId, key: &str, value: &str) {
        let mut agents = self.agents.lock().expect("terminal lock poisoned");
        let shell = agents
            .entry(agent.0.to_string())
            .or_insert_with(|| AgentShell {
                cwd: self.initial_cwd(),
                env: BTreeMap::new(),
                removes: BTreeSet::new(),
            });
        shell.env.insert(key.to_owned(), value.to_owned());
        // Keep the tracked sets disjoint: a set cancels a removal.
        shell.removes.remove(key);
    }

    /// Run one command in the agent's context and update the context
    /// (working directory) from what the command left behind. The command
    /// leads its own session; `timeout` reaps the whole group AND its
    /// detached escapees (the descendant tree — see the service docs),
    /// and so does the command's own clean exit.
    ///
    /// # Errors
    ///
    /// [`TerminalError::Spawn`] when bash cannot start;
    /// [`TerminalError::Wait`] when waiting fails.
    ///
    /// # Panics
    ///
    /// Panics if the lock is poisoned.
    pub fn run(
        self: &Arc<Self>,
        agent: &AgentId,
        command: &str,
        timeout: Duration,
    ) -> Result<TerminalOutcome, TerminalError> {
        self.run_inner(agent, command, timeout, None)
    }

    /// Like [`run`](Self::run), but the command aborts the moment
    /// `token` flips: the process group is killed where it stands and
    /// the outcome reports `cancelled`. A token already flipped before
    /// the spawn means the command never runs at all and the context
    /// stands exactly as it was.
    ///
    /// # Errors
    ///
    /// [`TerminalError::Spawn`] when bash cannot start;
    /// [`TerminalError::Wait`] when waiting fails.
    ///
    /// # Panics
    ///
    /// Panics if the lock is poisoned.
    pub fn run_cancellable(
        self: &Arc<Self>,
        agent: &AgentId,
        command: &str,
        timeout: Duration,
        token: &CancellationToken,
    ) -> Result<TerminalOutcome, TerminalError> {
        self.run_inner(agent, command, timeout, Some(token))
    }

    fn run_inner(
        self: &Arc<Self>,
        agent: &AgentId,
        command: &str,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<TerminalOutcome, TerminalError> {
        // RT-4: a token flipped BEFORE the spawn means the command never
        // runs — not even an agent context is created for it.
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            let cwd = self
                .agents
                .lock()
                .expect("terminal lock poisoned")
                .get(&agent.0.to_string())
                .map_or_else(|| self.initial_cwd(), |shell| shell.cwd.clone());
            return Ok(TerminalOutcome {
                output: String::new(),
                exit_code: None,
                timed_out: false,
                truncated: false,
                cancelled: true,
                cwd,
            });
        }

        // The private state file lives in the service's verified
        // directory; a directory that fails its checks refuses the run
        // before anything spawns (fail closed, F1).
        let state_file = self
            .state_file_for(agent)
            .map_err(TerminalError::StateDir)?;

        let shell = {
            let mut agents = self.agents.lock().expect("terminal lock poisoned");
            agents
                .entry(agent.0.to_string())
                .or_insert_with(|| AgentShell {
                    cwd: self.initial_cwd(),
                    env: BTreeMap::new(),
                    removes: BTreeSet::new(),
                })
                .clone()
        };

        let script = script_for(command, &shell.env, &state_file);
        let (_leader, leader_start, mut child, recovered_to) =
            self.spawn_booked(&script, &shell)?;
        let waited = wait_with_drain(&mut child, timeout, self.output_bound, cancel, leader_start)?;
        let (exit_code, collected, timed_out, overflowed, cancelled) = (
            waited.exit_code,
            waited.collected,
            waited.timed_out,
            waited.overflowed,
            waited.cancelled,
        );

        // The sliding window already holds at most `output_bound` bytes.
        let mut output = String::from_utf8_lossy(&collected).into_owned();
        if let Some(note) = recovered_to {
            output.insert_str(0, &note);
        }
        let truncated = overflowed;
        // ATTACK (hunt, critical): a KILLED command (timeout or
        // cancellation) leaves bash dead before it can finish writing
        // its own state, so whatever the captured output or state file
        // contains is ATTACKER-CONTROLLED (any command can echo a fake
        // sentinel or truncate the file mid-write). Adoption is skipped
        // entirely on a kill; the previous state stands.
        let mut dropped_env = 0_usize;
        let mut cwd_dropped = false;
        let (cwd, captured_delta) = if timed_out || cancelled {
            (shell.cwd, None)
        } else {
            let adopted = adopt_state(&state_file, &shell.cwd);
            dropped_env = adopted.dropped_env;
            cwd_dropped = adopted.cwd_dropped;
            (adopted.cwd, adopted.delta)
        };
        remove_state_files(&state_file);
        if timed_out {
            output.push_str("\n[prax] killed by timeout");
        }
        if truncated {
            output.push_str("\n[prax] output truncated");
        }
        if dropped_env > 0 {
            let _ = write!(
                output,
                "\n[prax] note: {dropped_env} tracked variable(s) were \
                 dropped at capture (key/value/size bounds)"
            );
        }
        if cwd_dropped {
            let _ = write!(
                output,
                "\n[prax] note: the captured working directory could not \
                 be decoded; the previous directory stands"
            );
        }
        self.adopt_context(agent, &cwd, captured_delta);
        Ok(TerminalOutcome {
            output,
            exit_code,
            timed_out,
            truncated,
            cancelled,
            cwd,
        })
    }

    fn home_default() -> String {
        std::env::var("HOME").unwrap_or_else(|_| ".".to_owned())
    }

    /// A read-only snapshot of the agent's shell context — the working
    /// directory and the tracked delta — for a spawn that must start
    /// where the agent is (a background task) but must never write the
    /// tracked state back: its completion is out of band, and adopting
    /// it would race whatever the foreground runs next.
    pub(crate) fn background_context(
        &self,
        agent: &AgentId,
    ) -> (String, BTreeMap<String, String>, BTreeSet<String>) {
        self.agents
            .lock()
            .expect("terminal lock poisoned")
            .get(&agent.0.to_string())
            .map_or_else(
                || (self.initial_cwd(), BTreeMap::new(), BTreeSet::new()),
                |shell| (shell.cwd.clone(), shell.env.clone(), shell.removes.clone()),
            )
    }

    /// Spawn the wrapper script in the agent's stored directory, falling
    /// back to the baseline when that directory no longer exists (RED-
    /// TEAM: a deleted cwd, `rm -rf` of the working directory or a tmp
    /// cleanup, used to brick the session — every later spawn died with
    /// ENOENT and nothing could recover it). The fallback SAYS so in the
    /// returned note.
    ///
    /// # Errors
    ///
    /// [`TerminalError::Spawn`] when neither directory can host the
    /// spawn.
    fn spawn_with_recovery(
        self: &Arc<Self>,
        script: &str,
        shell: &AgentShell,
    ) -> Result<(std::process::Child, Option<String>), TerminalError> {
        match spawn_shell(script, &shell.cwd, &shell.env, &shell.removes) {
            Ok(child) => Ok((child, None)),
            Err(_) if !std::path::Path::new(&shell.cwd).exists() => {
                let child = spawn_shell(script, &self.initial_cwd(), &shell.env, &shell.removes)
                    .map_err(|error| TerminalError::Spawn(error.to_string()))?;
                let note = format!(
                    "[prax] the previous working directory `{}` no longer \
                     exists; recovered to `{}`\n",
                    shell.cwd,
                    self.initial_cwd()
                );
                Ok((child, Some(note)))
            }
            Err(error) => Err(TerminalError::Spawn(error.to_string())),
        }
    }

    /// Spawn the wrapper and book the leader's session in the live-
    /// leader book. The returned [`LeaderSession`] must be bound in the
    /// CALLER's scope — the booking has to outlive every kill path of
    /// the command. The fork joins the book only after the fork itself,
    /// so a concurrent kill pass cannot attribute the forked-but-
    /// unregistered leader as an adopted escapee: the spawn gate is
    /// held until the registration lands, and both flips move under the
    /// book's one lock.
    ///
    /// # Errors
    ///
    /// [`TerminalError::Spawn`] when neither directory can host the
    /// spawn.
    fn spawn_booked(
        self: &Arc<Self>,
        script: &str,
        shell: &AgentShell,
    ) -> Result<
        (
            LeaderSession,
            Option<u64>,
            std::process::Child,
            Option<String>,
        ),
        TerminalError,
    > {
        let _in_flight = SpawnInFlight::begin();
        let (child, recovered_to) = self.spawn_with_recovery(script, shell)?;
        let leader_start = process_starttime(child.id());
        let leader = LeaderSession::register(child.id());
        Ok((leader, leader_start, child, recovered_to))
    }

    /// Fold one command's captured state into the agent's tracked
    /// context: the adopted cwd replaces the old one, and the delta
    /// MERGES — the captured environment is a delta over the tracked
    /// state, not a replacement (round-3 fix), so exports the command
    /// never touched, and the operator environment inherited at spawn,
    /// stand as they were.
    ///
    /// # Panics
    ///
    /// Panics if the lock is poisoned.
    fn adopt_context(&self, agent: &AgentId, cwd: &str, delta: Option<EnvDelta>) {
        let mut agents = self.agents.lock().expect("terminal lock poisoned");
        let Some(shell_state) = agents.get_mut(&agent.0.to_string()) else {
            return;
        };
        cwd.clone_into(&mut shell_state.cwd);
        let Some(delta) = delta else {
            return;
        };
        // Removals land first: a variable whose VALUE this command
        // changed also appears in the removal list (its old declare
        // line left the snapshot), and its new value must win, not
        // nothing. A removal is also REMEMBERED, so an
        // operator-inherited key stays gone across spawns (round-4:
        // spawn re-inherits the operator env, which would undo a bare
        // `env.remove`); a set clears its removal, keeping the tracked
        // sets disjoint with `env` always the winner.
        for key in delta.removes {
            shell_state.env.remove(&key);
            shell_state.removes.insert(key);
        }
        for (key, value) in delta.sets {
            shell_state.removes.remove(&key);
            shell_state.env.insert(key, value);
        }
    }

    /// This service's private state file for `agent`, inside the verified
    /// private state directory (created and verified once per service —
    /// see the module threat model). Errors carry [`TerminalError::StateDir`]
    /// at the caller: a directory that fails its checks refuses every run.
    fn state_file_for(&self, agent: &prax_contract::session::AgentId) -> Result<PathBuf, String> {
        let dir = self.state_dir()?;
        Ok(dir.join(format!("{}-{}.state", agent.0.simple(), std::process::id())))
    }

    /// The verified private state directory, created on first use: stale
    /// siblings of dead pids swept, then `mkdir(0700)` of an unguessable
    /// `prax-shell-state-<pid>-<random>` under `$XDG_RUNTIME_DIR` (when
    /// that is a directory owned by this effective uid) or the temp dir,
    /// then a hard verification — anything else fails closed.
    fn state_dir(&self) -> Result<PathBuf, String> {
        self.state_dir
            .get_or_init(|| {
                #[cfg(test)]
                let injected = self.test_state_dir.clone();
                #[cfg(not(test))]
                let injected = None::<(PathBuf, String)>;
                let (parent, leaf) = match injected {
                    Some(injected) => injected,
                    None => (
                        runtime_state_parent(),
                        format!(
                            "prax-shell-state-{}-{}",
                            std::process::id(),
                            uuid::Uuid::new_v4().simple()
                        ),
                    ),
                };
                sweep_stale_state_dirs(&parent);
                ensure_state_dir(&parent, &leaf)
            })
            .clone()
    }
}

/// Spawn one wrapper script as its own process group in `cwd`, with the
/// tracked delta applied to the operator environment: keys in `removes`
/// stripped first, tracked exports overlaid after.
///
/// # Errors
///
/// The underlying `spawn` failure, verbatim.
pub(crate) fn spawn_shell(
    script: &str,
    cwd: &str,
    env: &BTreeMap<String, String>,
    removes: &BTreeSet<String>,
) -> Result<std::process::Child, std::io::Error> {
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    // Round-4: tracked removals strip operator-inherited keys BEFORE the
    // tracked exports overlay the rest — an unset must survive the
    // re-inherit.
    for key in removes {
        command.env_remove(key);
    }
    // RT-2 (red-team, critical ×5 reports): env_clear
    // stripped the operator env (HOME, CC, cargo linker
    // vars...) and every in-agent build died with "linker
    // cc not found". Inherit the operator env; tracked
    // exports overlay it.
    command.envs(env);
    // Give the child its own SESSION *before exec* — `setsid(2)` makes
    // the wrapper group AND session leader (pid == pgid == sid), so
    // every descendant that never calls `setsid` itself stays in the
    // leader's session for its whole life, wherever it is reparented,
    // and `killpg(leader)` still reaches the whole group. There is no
    // controlling terminal to lose (stdin is /dev/null), and the
    // `setsid(1)` UTILITY still works inside a command: it forks when
    // its caller already leads a group. A post-spawn change would race
    // the child's exec and lose (EACCES), which would leave timeouts
    // killing nobody.
    //
    // SAFETY: the pre_exec closure performs exactly one async-
    // signal-safe libc call (setsid) between fork and exec;
    // nothing here allocates or touches thread state. The fresh fork
    // cannot already lead a process group — its pgid is inherited from
    // this process, so its pid differs from its pgid and `setsid`
    // cannot fail with EPERM here.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(std::io::Error::from)
        });
    }
    command.spawn()
}

/// The book of live command leaders: the pids of every foreground run
/// and tracked background task from spawn until its kill paths
/// complete, plus a gate count of spawns in flight (a leader is
/// registered only after its fork — the gate keeps a concurrent kill
/// pass from attributing the forked-but-unregistered leader as an
/// adopted escapee; both flips move under this one lock). Session ids
/// equal leader pids by construction (the wrapper calls `setsid` in
/// `pre_exec`), so the live set IS the set of sessions a tree kill must
/// never attribute to itself — another agent's concurrent command, and
/// its whole descendant tree, is exempt.
#[derive(Clone)]
struct LeaderBook {
    live: BTreeSet<u32>,
    spawning: usize,
}

static LIVE_LEADERS: Mutex<LeaderBook> = Mutex::new(LeaderBook {
    live: BTreeSet::new(),
    spawning: 0,
});

/// Marks one spawn in flight; held until the leader's pid is registered.
pub(crate) struct SpawnInFlight;

impl SpawnInFlight {
    pub(crate) fn begin() -> Self {
        LIVE_LEADERS
            .lock()
            .expect("live-leader book poisoned")
            .spawning += 1;
        Self
    }
}

impl Drop for SpawnInFlight {
    fn drop(&mut self) {
        LIVE_LEADERS
            .lock()
            .expect("live-leader book poisoned")
            .spawning -= 1;
    }
}

/// Books a command leader's session — idempotent. The guard form
/// ([`LeaderSession`]) suits a command whose lifetime is one call; a
/// background task outlives its spawning call and books explicitly,
/// releasing with [`unregister_leader_session`].
pub(crate) fn register_leader_session(pid: u32) {
    LIVE_LEADERS
        .lock()
        .expect("live-leader book poisoned")
        .live
        .insert(pid);
}

/// Keeps one command leader's pid in [`LIVE_LEADERS`] for the command's
/// whole lifetime; dropping it releases the session. A background task
/// outlives its spawning call, so it books with
/// [`register_leader_session`] and releases with
/// [`unregister_leader_session`] instead.
struct LeaderSession(u32);

impl LeaderSession {
    /// Books `pid`, whose session id equals it by construction.
    fn register(pid: u32) -> Self {
        register_leader_session(pid);
        Self(pid)
    }
}

impl Drop for LeaderSession {
    fn drop(&mut self) {
        unregister_leader_session(self.0);
    }
}

/// Releases a command leader's session booking — idempotent.
pub(crate) fn unregister_leader_session(pid: u32) {
    LIVE_LEADERS
        .lock()
        .expect("live-leader book poisoned")
        .live
        .remove(&pid);
}

/// A snapshot of the live-leader book for one attribution pass.
fn live_leaders() -> LeaderBook {
    LIVE_LEADERS
        .lock()
        .expect("live-leader book poisoned")
        .clone()
}

/// This process's own session id, read once — where every plain fork of
/// prax lives (MCP servers, hooks), and which the adoption rule must
/// therefore exempt. `None` when the kernel refuses: the adoption rule
/// then stands down entirely rather than risk a wrong kill.
fn prax_session_id() -> Option<u32> {
    static PRAX_SID: OnceLock<Option<u32>> = OnceLock::new();
    *PRAX_SID.get_or_init(|| {
        nix::unistd::getsid(None)
            .ok()
            .and_then(|sid| u32::try_from(sid.as_raw()).ok())
    })
}

/// SIGKILL the process tree of one recorded command leader — the kill
/// handle a tracked background task carries instead of its `Child` (the
/// reaper thread owns that) and the foreground engine's kill path.
/// `leader_start` is the leader's /proc start time recorded at spawn
/// (`None` when /proc was unreadable then): the group kill re-verifies
/// it, and every individual signal re-verifies the target's own, so a
/// pid recycled since the recording receives nothing.
pub(crate) fn kill_process_tree_by_pid(pid: u32, leader_start: Option<u64>) {
    kill_recorded_leaders(&[(pid, leader_start)]);
}

/// SIGKILL everything attributable to the recorded command leaders and
/// reap the killed set. Three attributions over one /proc snapshot (see
/// the service docs): the ppid-chain descendants of each leader
/// (`setsid` changes session and group, never the parent — the roots
/// travel as VALUES, so the walk works even when the leader was already
/// reaped and its own /proc entry is gone), every process still in a
/// leader's session (the wrapper leads its session by construction, so
/// `set -m` jobs, `nohup`, `disown` and `( ... ) &` subshells are
/// attributed wherever they are reparented), and prax's ADOPTED
/// escapees — the orphans whose `setsid`-ed ancestry died before the
/// snapshot (see [`adopted_escapees`]). A session is attributed only
/// while its pid still names the recorded leader (a recycled pid leads
/// a stranger's session); a leader whose pid still exists with the
/// recorded start time also loses its whole process group to `killpg`.
/// A straggler pass — a short grace, then a second snapshot re-rooted
/// at the recorded members — catches forks started by dying members; it
/// is SKIPPED when the first snapshot attributed no live process and no
/// group kill landed, so a clean command pays neither the grace nor the
/// second scan. With no /proc at all, this degrades honestly to the
/// plain group kill.
pub(crate) fn kill_recorded_leaders(leaders: &[(u32, Option<u64>)]) {
    ensure_child_subreaper();
    let rows = proc_process_map();
    let book = live_leaders();
    let first = attribute(leaders, &leader_pids(leaders), &rows, &book);
    let group_killed = kill_groups(leaders);
    kill_attributed(&first, &rows);
    // Reap exactly the set recorded, before anything else can observe
    // the zombies: prax (the child subreaper) adopted them, and nothing
    // else in prax reaps adopted children.
    reap_killed(&first, leaders);
    let attributed_alive = first
        .iter()
        .any(|pid| rows.get(pid).is_some_and(|row| row.state != 'Z'));
    if !attributed_alive && !group_killed {
        // Nothing of these commands was alive in the snapshot (a clean
        // exit leaves nothing attributed): no straggler window to
        // sweep — the grace must not tax every clean command.
        return;
    }
    #[cfg(test)]
    STRAGGLER_PASS_RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::thread::sleep(TREE_KILL_GRACE);
    let rows = proc_process_map();
    let book = live_leaders();
    let mut walk_roots = leader_pids(leaders);
    walk_roots.extend(first.iter().copied());
    let stragglers = attribute(leaders, &walk_roots, &rows, &book);
    kill_attributed(&stragglers, &rows);
    reap_killed(&stragglers, leaders);
}

/// The recorded leaders' pids, as walk roots.
fn leader_pids(leaders: &[(u32, Option<u64>)]) -> Vec<u32> {
    leaders.iter().map(|&(pid, _)| pid).collect()
}

/// One attribution pass: ppid-chain descendants of `walk_roots`, the
/// session of every leader whose pid still names it, and prax's adopted
/// escapees.
fn attribute(
    leaders: &[(u32, Option<u64>)],
    walk_roots: &[u32],
    rows: &BTreeMap<u32, ProcRow>,
    book: &LeaderBook,
) -> BTreeSet<u32> {
    let mut found = descendants_of(walk_roots, rows);
    for &(pid, start) in leaders {
        if session_attributable(rows, pid, start) {
            found.extend(session_members(pid, rows));
        }
    }
    found.extend(adopted_escapees(rows, book));
    found
}

/// `killpg` each recorded leader's group — only while /proc still shows
/// the leader itself with its recorded start time, so an exited (and
/// reaped or recycled) pid cannot group-kill a stranger's tree. A
/// leader without a recorded start time (/proc unreadable at spawn)
/// degrades to the unconditional signal.
fn kill_groups(leaders: &[(u32, Option<u64>)]) -> bool {
    let mut killed = false;
    for &(pid, start) in leaders {
        let Ok(raw) = i32::try_from(pid) else {
            continue;
        };
        if let Some(recorded) = start
            && process_starttime(pid) != Some(recorded)
        {
            continue; // gone (reaped) or recycled: no group of ours to kill
        }
        if signal::killpg(Pid::from_raw(raw), Signal::SIGKILL).is_ok() {
            killed = true;
        }
    }
    killed
}

/// SIGKILL each attributed pid — only if it still exists with the start
/// time the snapshot recorded: a pid recycled between the snapshot and
/// its kill must never receive the escapee's signal. A snapshot row
/// without a readable start time degrades to the unconditional signal.
fn kill_attributed(pids: &BTreeSet<u32>, rows: &BTreeMap<u32, ProcRow>) {
    for pid in pids {
        let recorded = rows.get(pid).and_then(|row| row.starttime);
        if let Some(recorded) = recorded
            && process_starttime(*pid) != Some(recorded)
        {
            continue; // gone or recycled since the snapshot: no signal
        }
        if let Ok(raw) = i32::try_from(*pid) {
            let _ = signal::kill(Pid::from_raw(raw), Signal::SIGKILL);
        }
    }
}

/// Whether the recorded leader's SESSION may still be attributed to its
/// command: the pid must be absent from the snapshot (the leader was
/// reaped — its members outlive it, and the pid is not yet recycled as
/// far as this snapshot shows) or still carry its recorded start time.
/// An unrecorded start time cannot be checked and trusts the pid.
fn session_attributable(rows: &BTreeMap<u32, ProcRow>, pid: u32, start: Option<u64>) -> bool {
    match (rows.get(&pid).and_then(|row| row.starttime), start) {
        (Some(current), Some(recorded)) => current == recorded,
        _ => true,
    }
}

/// Every process in the session the leader `pid` built (`sid == pid`
/// for every descendant that never called `setsid` itself), prax
/// excluded.
fn session_members(pid: u32, rows: &BTreeMap<u32, ProcRow>) -> Vec<u32> {
    let prax = std::process::id();
    rows.iter()
        .filter(|(row_pid, row)| **row_pid != prax && row.sid == pid)
        .map(|(row_pid, _)| *row_pid)
        .collect()
}

/// How long a tree kill keeps trying to reap the set it signalled.
/// SIGKILL makes dying immediate; only the reparenting of an orphan
/// whose parent died mid-pass can lag a little.
const REAP_BUDGET: Duration = Duration::from_millis(100);

/// How many straggler windows (grace + second scan) the engine actually
/// ran in this process — test observability for the clean-exit skip,
/// compiled out of normal builds. The unit-test binary is the only
/// place the count is trustworthy: the parallel integration suite's
/// escapee tests make every kill pass legitimately sweep foreign
/// strays, which would count here too.
#[cfg(test)]
static STRAGGLER_PASS_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Reap exactly the set this kill recorded — each pid waited with
/// `WNOHANG` in a bounded loop, stopping at once on `ECHILD` (not
/// prax's child) or `ESRCH` (gone). NEVER a blanket `waitpid(-1)`: that
/// would steal the exit statuses of prax's legitimate children (MCP
/// servers, hooks) owned by other threads. The command leaders
/// themselves are excluded — their statuses belong to the foreground
/// `child.wait()` or the background reaper thread.
fn reap_killed(killed: &BTreeSet<u32>, leaders: &[(u32, Option<u64>)]) {
    if killed.is_empty() {
        return;
    }
    let leader_pids: BTreeSet<u32> = leaders.iter().map(|&(pid, _)| pid).collect();
    let mut pending: Vec<u32> = killed.difference(&leader_pids).copied().collect();
    let deadline = Instant::now() + REAP_BUDGET;
    while !pending.is_empty() && Instant::now() < deadline {
        pending.retain(|&pid| {
            let Ok(raw) = i32::try_from(pid) else {
                return false;
            };
            match waitpid(Pid::from_raw(raw), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => true, // still dying: retry
                // Reaped, or not ours to wait (ECHILD), or gone (ESRCH):
                // every one of those ends this pid's reaping.
                Ok(_) | Err(_) => false,
            }
        });
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Grace between the first tree snapshot+kill and the straggler pass:
/// long enough for a fork started by a dying member to surface, short
/// enough not to tax a command's exit.
const TREE_KILL_GRACE: Duration = Duration::from_millis(50);

/// One /proc snapshot row: what the tree kill needs to attribute, walk,
/// and re-verify a process.
struct ProcRow {
    ppid: u32,
    /// Session id — a process that called `setsid()` LEADS its own
    /// session (sid == pid).
    sid: u32,
    /// Process state; zombies ('Z') are already dead, only awaiting
    /// reaping, and must not read as live escapees.
    state: char,
    /// Field 22 of stat — start time in clock ticks since boot, the
    /// identity a kill re-verifies right before signaling. `None` when
    /// the field exists but does not parse (no Linux kernel ships such
    /// a stat): that process's kill degrades to unconditional, the
    /// pre-verification behavior.
    starttime: Option<u64>,
}

/// The fixed-order fields one /proc/<pid>/stat body carries after the
/// comm (which may contain spaces and ')' characters, so everything
/// after the LAST ')' is fixed-order): state, ppid, pgrp, sid, …, and
/// field 22, the start time. A body shorter than field 22 parses to
/// [`Option::None`] and its row is skipped — with a stat that
/// incomplete, attribution cannot be trusted.
fn parse_stat(stat: &str) -> Option<(char, u32, u32, Option<u64>)> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse().ok()?;
    fields.next()?; // pgrp — not needed (the group kill is keyed on the leader pid)
    let sid = fields.next()?.parse().ok()?;
    // starttime is field 22: fifteen fixed-order fields after sid.
    let starttime = fields.nth(15)?.parse().ok();
    Some((state, ppid, sid, starttime))
}

/// Field 22 of `/proc/<pid>/stat` — the process's start time in clock
/// ticks since boot, the identity a kill re-verifies immediately before
/// signaling (a recycled pid carries a different one). `None` when the
/// entry is gone or unreadable.
pub(crate) fn process_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(&stat).and_then(|(_, _, _, starttime)| starttime)
}

/// One /proc snapshot: pid → row for every process with a readable
/// stat. Empty when /proc is unavailable — the tree kill then degrades
/// to the plain group kill.
fn proc_process_map() -> BTreeMap<u32, ProcRow> {
    let mut rows = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return rows;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue; // exited between the listing and the read
        };
        let Some((state, ppid, sid, starttime)) = parse_stat(&stat) else {
            continue;
        };
        if let Ok(pid) = name.parse() {
            rows.insert(
                pid,
                ProcRow {
                    ppid,
                    sid,
                    state,
                    starttime,
                },
            );
        }
    }
    rows
}

/// Every process whose ancestry reaches one of `roots` through ppid
/// chains — setsid changes session and group, never the parent. Roots
/// are ppid VALUES, so a reaped leader still roots its surviving
/// descendants. This process is never included (prax itself is an
/// ancestor of the command, never a descendant — and MCP servers or
/// hooks, legitimate prax children, stay untouched: only attributed
/// descendants die).
fn descendants_of(roots: &[u32], rows: &BTreeMap<u32, ProcRow>) -> BTreeSet<u32> {
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (&pid, row) in rows {
        children.entry(row.ppid).or_default().push(pid);
    }
    let mut found = BTreeSet::new();
    let mut queue: VecDeque<u32> = roots.iter().copied().collect();
    while let Some(pid) = queue.pop_front() {
        for child in children.get(&pid).into_iter().flatten() {
            if *child == std::process::id() || !found.insert(*child) {
                continue;
            }
            queue.push_back(*child);
        }
    }
    found
}

/// Reparented escapees attributed by ADOPTION: with prax as a child
/// subreaper, a command descendant that outlived its whole ancestry is
/// a DIRECT child of prax, its ppid chain erased. It is an escapee when
/// its session is neither prax's own (where every plain fork of prax —
/// MCP servers, hooks — lives) nor the session of a LIVE command leader
/// (see [`LIVE_LEADERS`]). This is what catches the worker whose
/// `setsid`-ed parent already exited — the reparented foreign-session
/// orphan invisible to both the ppid walk and the session rule: a
/// `set -m` job, a `nohup`/`disown`ed worker, a double-forked daemon —
/// everything short of a nested `setsid` whose reparenting never lands
/// on prax. Zombies are excluded (already dead, only awaiting reaping;
/// the ones a kill created are reaped by [`reap_killed`]). While a
/// spawn is in flight the rule stands down: a forked-but-unregistered
/// leader (own session already, not yet in the book) would look
/// adopted. A live leader's WHOLE session is exempt, so another agent's
/// concurrent command — leader and descendants — is never touched.
fn adopted_escapees(rows: &BTreeMap<u32, ProcRow>, book: &LeaderBook) -> BTreeSet<u32> {
    let Some(prax_sid) = prax_session_id() else {
        return BTreeSet::new();
    };
    if book.spawning > 0 {
        return BTreeSet::new();
    }
    let prax = std::process::id();
    rows.iter()
        .filter(|(pid, row)| {
            **pid != prax
                && row.ppid == prax
                && row.state != 'Z'
                && row.sid != prax_sid
                && !book.live.contains(&row.sid)
        })
        .map(|(pid, _)| *pid)
        .collect()
}

/// Process-wide, once: prax adopts double-forked orphans of the
/// commands it ran (`PR_SET_CHILD_SUBREAPER`) instead of leaving them
/// to init — that is why the tree kill can still reach such an orphan
/// as prax's own child (as a session leader — see
/// [`adopted_escapees`]). Set at engine CONSTRUCTION, before any
/// command can spawn: an escapee whose leader dies before the flag
/// exists reparents elsewhere, and its ancestry is gone for good. A
/// documented, process-wide side effect of running the engine.
fn ensure_child_subreaper() {
    static SUBREAPER: std::sync::Once = std::sync::Once::new();
    SUBREAPER.call_once(|| {
        // SAFETY: prctl(PR_SET_CHILD_SUBREAPER) flips one process-wide
        // kernel flag; it takes no pointers, allocates nothing, and is
        // async-signal-safe. Failure (an ancient kernel) is ignored:
        // the tree kill still reaches descendants that kept their
        // ancestry.
        unsafe {
            nix::libc::prctl(
                nix::libc::PR_SET_CHILD_SUBREAPER,
                nix::libc::c_ulong::from(1_u8),
                nix::libc::c_ulong::from(0_u8),
                nix::libc::c_ulong::from(0_u8),
                nix::libc::c_ulong::from(0_u8),
            );
        }
    });
}

/// What one `wait_with_drain` produced — named fields, because bare
/// bools in a positional tuple invite silent swaps at the call site.
struct Waited {
    /// The command's own exit code (`None` when a kill ended it).
    exit_code: Option<i32>,
    /// The sliding output window (at most `bound` bytes, the tail).
    collected: Vec<u8>,
    /// Whether the timeout killed the process group.
    timed_out: bool,
    /// Whether bytes were dropped once the window filled.
    overflowed: bool,
    /// Whether a cancellation killed the process group.
    cancelled: bool,
}

/// Wait for `child` to exit (killing the process group at `timeout` or
/// the moment `cancel` flips), draining stdout into a sliding window as
/// it arrives so the pipe never blocks the child.
///
/// # Errors
///
/// [`TerminalError::Wait`] when the wait itself fails.
fn wait_with_drain(
    child: &mut std::process::Child,
    timeout: Duration,
    bound: usize,
    cancel: Option<&CancellationToken>,
    leader_start: Option<u64>,
) -> Result<Waited, TerminalError> {
    // The pipe must never block the wait loop: O_NONBLOCK makes drain
    // reads stop at WouldBlock instead of sleeping for more data.
    set_stdout_nonblocking(child);
    let started = Instant::now();
    let mut collected: Vec<u8> = Vec::new();
    let mut timed_out = false;
    let mut overflowed = false;
    let mut cancelled = false;
    let exit_code = loop {
        let waited = child
            .try_wait()
            .map_err(|error| TerminalError::Wait(error.to_string()))?;
        if let Some(status) = waited {
            break status.code();
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            // Reap the whole process tree.
            kill_process_tree_by_pid(child.id(), leader_start);
            let _ = child.wait();
            break None;
        }
        // RT-4: the batch token flipped mid-command — kill the tree
        // where it stands and report the run cancelled. Checked AFTER
        // the exit and timeout polls, so a command that already
        // finished keeps its honest outcome and a timeout firing in the
        // same tick still wins the race.
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            cancelled = true;
            kill_process_tree_by_pid(child.id(), leader_start);
            let _ = child.wait();
            break None;
        }
        drain_available(child, &mut collected, bound, &mut overflowed);
        std::thread::sleep(Duration::from_millis(5));
    };
    // APPROVED: reap on EVERY exit path — a clean leader exit included.
    // Backgrounded grandchildren (and their detached escapees) do not
    // survive their command; the verified kills no-op on a tree that is
    // already gone.
    kill_process_tree_by_pid(child.id(), leader_start);
    drain_available(child, &mut collected, bound, &mut overflowed);
    let _ = child.wait();
    Ok(Waited {
        exit_code,
        collected,
        timed_out,
        overflowed,
        cancelled,
    })
}

/// Put the child's stdout in nonblocking mode, so a drain read stops at
/// `WouldBlock` instead of sleeping for more data — the wait loops
/// (foreground and background reaper) share this.
pub(crate) fn set_stdout_nonblocking(child: &mut std::process::Child) {
    if let Some(stdout) = child.stdout.as_ref() {
        let fd = stdout.as_raw_fd();
        let _ = nix::fcntl::fcntl(
            fd,
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        );
    }
}

/// Read whatever stdout bytes are available without blocking.
/// Drain the nonblocking pipe into a sliding window: keep reading (so
/// the child never blocks on a full pipe) but retain only the last
/// `bound` bytes — the tail, where the sentinels live. Sets `overflowed`
/// the first time bytes are dropped.
pub(crate) fn drain_available(
    child: &mut std::process::Child,
    sink: &mut Vec<u8>,
    bound: usize,
    overflowed: &mut bool,
) {
    use std::io::Read;
    let Some(stdout) = child.stdout.as_mut() else {
        return;
    };
    let mut chunk = [0_u8; 8192];
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => break, // WouldBlock included: nothing more now
            Ok(n) => {
                sink.extend_from_slice(&chunk[..n]);
                if sink.len() > bound {
                    *overflowed = true;
                    let excess = sink.len() - bound;
                    sink.drain(..excess);
                }
            }
        }
    }
}

/// What one command CHANGED in the tracked shell state: variables it
/// set or re-exported (`sets`) and variables it removed (`removes`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EnvDelta {
    sets: BTreeMap<String, String>,
    removes: Vec<String>,
}

/// Bound on the decoded delta payload. The old 128-ENTRY cap sized a
/// FULL-environment snapshot, which is exactly what pushed operator
/// secrets into the state file and let ambient variables crowd model
/// exports out at the cap (the drop-note then fired on noise). The
/// file now carries only the delta, so the honest bound is the
/// payload SIZE — the old worst case, 128 entries at 8 KiB values.
/// Exporting more variables than the old cap persists; a chatty
/// command still cannot balloon agent state.
const DELTA_PAYLOAD_BOUND_BYTES: usize = 128 * 8192;

/// Per-entry bound on a decoded variable VALUE in bytes — the same 8 KiB
/// per-entry cap the old whole-environment capture bounded values by.
const MAX_VALUE_BYTES: usize = 8192;

/// The encoded twin of [`MAX_VALUE_BYTES`]: values travel base64, 4
/// chars per 3 bytes, so 8192 decoded bytes is exactly 10924 encoded
/// chars (ceil(8192 / 3) = 2731 groups). A cheap pre-filter keeps
/// decoding bounded before any allocation.
const MAX_ENCODED_VALUE_CHARS: usize = 4 * 2731;

/// A variable name bash can export: a C identifier (the export
/// attribute only ever attaches to these, so delta keys and removal
/// names are identifiers; anything else in the payload is junk and is
/// skipped).
fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(first) if first == '_' || first.is_ascii_alphabetic())
        && chars.all(|rest| rest == '_' || rest.is_ascii_alphanumeric())
}

/// Decode one per-key VALUE: base64 bytes back to UTF-8, bounded by
/// [`MAX_ENCODED_VALUE_CHARS`]. `None` on anything undecodable — the
/// caller counts the drop.
fn decode_value(encoded: &str) -> Option<String> {
    use base64::Engine as _;
    if encoded.len() > MAX_ENCODED_VALUE_CHARS {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Decode the captured cwd line. The current wire format is `c` + base64
/// of the UTF-8 path (fx2): bytes a line-oriented protocol cannot carry
/// raw — a NEWLINE in a directory name — survive. A legacy file's raw
/// absolute path (older binaries wrote a bare `%s`-PWD line) still
/// adopts verbatim: it is a single line by construction, so nothing was
/// truncated. Anything else is refused — the caller keeps the previous
/// directory and notes the drop rather than adopting garbage.
fn decode_cwd(line: &str) -> Option<String> {
    use base64::Engine as _;
    if let Some(encoded) = line.strip_prefix('c') {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .ok()?;
        let decoded = String::from_utf8(bytes).ok()?;
        if decoded.is_empty() {
            return None;
        }
        return Some(decoded);
    }
    if line.starts_with('/') {
        return Some(line.to_owned());
    }
    None
}

/// What one command's state file yielded: the adopted working
/// directory, the environment delta it captured, whether the cwd line
/// was undecodable (the caller notes the drop), and how many env
/// entries were dropped at the capture bounds.
struct AdoptedState {
    cwd: String,
    delta: Option<EnvDelta>,
    cwd_dropped: bool,
    dropped_env: usize,
}

/// Read one command's captured state off the private state file. A
/// record missing its trailing rc line (the live-probed F1 half-write)
/// is refused WHOLESALE — the previous state stands, nothing is
/// adopted. An undecodable cwd line keeps `previous_cwd` too — adopting
/// garbage would strand every later spawn (the recovery path would then
/// fire on a directory that never existed).
fn adopt_state(state_file: &std::path::Path, previous_cwd: &str) -> AdoptedState {
    let raw = std::fs::read_to_string(state_file).unwrap_or_default();
    let lines: Vec<&str> = raw.lines().collect();
    // The complete record ends in the command's exit code; the wrapper
    // writes cwd, env delta, rc. Anything shorter is a partial write —
    // staged `.tmp` files never become visible under the real name, so
    // a real-name file without the rc line is not ours to trust.
    if lines.len() < 2
        || lines
            .last()
            .and_then(|line| line.parse::<i32>().ok())
            .is_none()
    {
        return AdoptedState {
            cwd: previous_cwd.to_owned(),
            delta: None,
            cwd_dropped: false,
            dropped_env: 0,
        };
    }
    let (cwd, cwd_dropped) = match lines.first() {
        Some(&line) if !line.is_empty() => match decode_cwd(line) {
            Some(decoded) => (decoded, false),
            None => (previous_cwd.to_owned(), true),
        },
        _ => (previous_cwd.to_owned(), false),
    };
    let (delta, dropped_env) = lines
        .get(1)
        .and_then(|line| decode_env(line))
        .map_or((None, 0), |(delta, dropped)| (Some(delta), dropped));
    AdoptedState {
        cwd,
        delta,
        cwd_dropped,
        dropped_env,
    }
}

/// Decode the captured delta (a `2` prefix, then base64 of per-entry
/// lines: `KEY=<base64 VALUE>` for sets, bare names for removals),
/// under the per-entry key/value bounds and the payload-size budget.
/// Values travel base64 per key so a multi-line value stays ONE
/// payload line — raw values (round-3 binaries, prefix `1`) used to be
/// truncated at the first newline, with their continuation lines
/// decoded as phantom removals of other tracked keys. Returns the
/// delta AND how many entries were dropped at the bounds — the caller
/// names the drops, because silence would leave the model believing
/// its exports survived. `None` refuses the payload outright: no or
/// unknown prefix (older binaries' files — prefix-less held the whole
/// operator environment, `1` carried raw values — and must never merge
/// into tracked state; their filenames carry their own dead pids and
/// are swept) or undecodable bytes.
fn decode_env(encoded: &str) -> Option<(EnvDelta, usize)> {
    use base64::Engine as _;
    let payload = encoded.trim().strip_prefix('2')?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(payload.as_bytes())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let mut delta = EnvDelta::default();
    let mut used = 0_usize;
    let mut dropped = 0_usize;
    for line in text.lines() {
        let Some((key, encoded_value)) = line.split_once('=') else {
            // A bare name: the command removed the variable.
            if is_valid_env_key(line) {
                delta.removes.push(line.to_owned());
            }
            continue;
        };
        let Some(value) = decode_value(encoded_value) else {
            dropped += 1;
            continue;
        };
        if !is_valid_env_key(key)
            || key.len() > 256
            || value.len() > MAX_VALUE_BYTES
            || used + key.len() + value.len() + 2 > DELTA_PAYLOAD_BOUND_BYTES
        {
            dropped += 1;
            continue;
        }
        used += key.len() + value.len() + 2;
        delta.sets.insert(key.to_owned(), value);
    }
    Some((delta, dropped))
}

/// The parent directory for the private state dir: `$XDG_RUNTIME_DIR`
/// when it is set AND is a directory owned by this effective uid (the
/// runtime dir is the one place another user cannot reach), else the
/// temp dir.
fn runtime_state_parent() -> PathBuf {
    if let Some(raw) = std::env::var_os("XDG_RUNTIME_DIR")
        && let Ok(meta) = std::fs::metadata(&raw)
        && meta.is_dir()
        && meta.uid() == Uid::effective().as_raw()
    {
        return PathBuf::from(raw);
    }
    std::env::temp_dir()
}

/// Create (or find) the private state dir at `parent/leaf` and verify
/// it hard: `mkdir(0700)` is atomic — it refuses an existing path, and
/// an already-present path (a name collision, however improbable with a
/// fresh random suffix) is only ever reused when it passes the same
/// verification. Anything hostile — a planted directory with loose
/// bits, a symlink — fails closed.
fn ensure_state_dir(parent: &std::path::Path, leaf: &str) -> Result<PathBuf, String> {
    let path = parent.join(leaf);
    match nix::unistd::mkdir(&path, nix::sys::stat::Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    }
    verify_private_dir(&path)?;
    Ok(path)
}

/// The hard verification: a REAL directory (not a symlink), owned by
/// this effective uid, with no group/other permission bits.
fn verify_private_dir(path: &std::path::Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("{} cannot be inspected: {error}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "{} is not a real directory (symlink or other)",
            path.display()
        ));
    }
    if meta.uid() != Uid::effective().as_raw() {
        return Err(format!(
            "{} is owned by uid {}, not this process's uid {}",
            path.display(),
            meta.uid(),
            Uid::effective().as_raw()
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} is group/other accessible: {:o}",
            path.display(),
            meta.mode()
        ));
    }
    Ok(())
}

/// Remove state DIRECTORIES of dead processes: the directory name
/// carries its owning pid (`prax-shell-state-<pid>-<random>`) and that
/// process is the only reader of anything inside. Live processes' dirs
/// — this one included — are never touched, and anything not matching
/// the exact pattern is left alone. Skipped entirely where /proc is
/// unavailable: liveness is undecidable there, and deleting a live
/// session's directory would be the worse failure.
fn sweep_stale_state_dirs(parent: &std::path::Path) {
    if !std::path::Path::new("/proc").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let Some(pid) = state_dir_pid(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if pid == std::process::id() || process_alive(pid) {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

/// The owning pid out of a state-directory name, `None` for anything
/// that does not match this engine's exact
/// `prax-shell-state-<pid>-<32-hex>` pattern.
fn state_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("prax-shell-state-")?;
    let (pid, random) = rest.split_once('-')?;
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if random.len() != 32 || !random.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse().ok()
}

/// The staging path of a state record: the wrapper writes the record
/// there and publishes it with `mv -f`, so the real name only ever
/// holds a complete record.
fn state_tmp_path(state_file: &std::path::Path) -> PathBuf {
    match state_file.file_name() {
        Some(name) => {
            let mut staged = name.to_os_string();
            staged.push(".tmp");
            state_file.with_file_name(staged)
        }
        None => state_file.to_owned(),
    }
}

/// Remove one run's state record and its staging twin — best effort in
/// both cases (a killed wrapper may have left only one of them).
fn remove_state_files(state_file: &std::path::Path) {
    let _ = std::fs::remove_file(state_file);
    let _ = std::fs::remove_file(state_tmp_path(state_file));
}

/// Whether a process with this pid exists right now (a /proc probe: no
/// signals sent, nothing allocated beyond the path).
fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Assemble one command's wrapper script.
///
/// `exec 2>&1` merges stderr into stdout (the model sees one stream);
/// prefix exports for tracked variables; an exported-key snapshot as
/// the delta baseline; run the command; then the state file carries
/// the final directory, ONLY what the command changed in the
/// environment (version-prefixed base64, single line), and the
/// command's own exit code — which becomes the script's exit code, so
/// the process status IS the command's status.
///
/// ATTACKS fixed here (hunt + red-team): (a) env values were re-injected
/// with Rust Debug quoting, which leaves `$()` and backticks
/// LIVE inside double quotes — values are now single-quoted
/// with proper escaping; (b) a command ending in `&` produced
/// the bash syntax error `&;` — the command is followed by a
/// newline so `&` terminates cleanly; (c) `env_clear` stripped
/// bash's own default PATH — the parent's PATH is inherited
/// unless the tracked env overrides it; (d) re-exporting a captured
/// `PWD` poisons the next command (see the loop below, and the delta
/// filter drops the shell's housekeeping keys entirely); (e) the old
/// whole-`printenv` capture copied the inherited OPERATOR environment
/// into the /tmp state file after every command — operator secrets
/// landed there, and ambient keys crowded model exports out at the
/// old entry cap; (f) the state file sat world-readable in /tmp — its
/// creation runs under a umask scoped to one subshell, 0600 regardless
/// of the operator's umask and without touching the command's own
/// file-creation behavior; (g) raw multi-line values broke the
/// line-oriented delta payload (truncated at the first newline,
/// continuation lines decoded as phantom removals) — each changed key
/// travels as `KEY=<base64 VALUE>`, one line-safe entry; (h) a
/// directory whose name contains a newline split the raw cwd line —
/// truncating the adopted cwd and swallowing the delta line — so the
/// cwd travels `c`-prefixed base64 (decoded by [`decode_cwd`]; a
/// legacy raw absolute path still adopts).
fn script_for(
    command: &str,
    env: &BTreeMap<String, String>,
    state_file: &std::path::Path,
) -> String {
    let mut script = wrapper_preamble(env);
    // State travels through a private file (RT-1 fix): stdout is
    // 100% the command's/model's — a backgrounded child can no
    // longer interleave anything onto tracked state.
    //
    // The file carries ONLY what this command CHANGED (round-3 fix):
    // the exported-key snapshot before the command is the baseline,
    // and the delta — keys added or changed (first comm), keys removed
    // (second comm), housekeeping PWD/OLDPWD/SHLVL/_ filtered out — is
    // what gets written. The operator environment the wrapper
    // inherited is NOT copied into the file: the old whole-`printenv`
    // capture wrote operator secrets (API tokens) into /tmp after
    // every command, and ambient keys crowded model exports out at the
    // old entry cap. LC_ALL pins sort/comm to byte order so the two
    // snapshots compare exactly regardless of locale. A `1` version
    // prefix on the payload lets the reader refuse files written by a
    // pre-delta binary (those held the whole operator environment and
    // must never merge into tracked state).
    let state_q = single_quoted(&state_file.to_string_lossy());
    // F1 (live-probed): the record is STAGED to a `.tmp` sibling and
    // published with one `mv -f`, so the real name only ever holds a
    // complete record — a reader (this engine, or a racing forger)
    // cannot observe or adopt a half-written file.
    let staged_q = single_quoted(&state_tmp_path(state_file).to_string_lossy());
    script.push_str("__prax_b=$(declare -px | LC_ALL=C sort) || :; ");
    script.push_str("__prax_rc=0; { ");
    script.push_str(command);
    // A newline (not `;`) before the rc capture: `&`-terminated
    // commands stay syntactically valid.
    script.push_str("\n__prax_rc=$?; }; ");
    script.push_str("__prax_a=$(declare -px | LC_ALL=C sort) || :; ");
    // The record is staged under a umask scoped to one subshell: 0600
    // no matter the operator's umask (round-4 fix), while the command
    // itself keeps its operator umask. All three lines land on the
    // staging file; the `mv -f` below publishes them atomically.
    // The cwd travels `c` + base64 (fx2): a directory whose name
    // contains a NEWLINE used to split the state file at the raw
    // newline — the adopted cwd truncated AND that command's env delta
    // (the next physical line) silently dropped. The `$( )` strips any
    // trailing newline base64 might add, keeping the file's line
    // positions exact.
    let _ = write!(
        script,
        "( umask 077; printf 'c%s' \"$(printf '%s' \"$PWD\" | base64 -w0)\" > {staged_q}; "
    );
    // The delta payload: a `2` version prefix, then base64 of the
    // changed keys (first comm: added or value-changed, each emitted as
    // `KEY=<base64 VALUE>` so a multi-line value stays ONE payload
    // line — round-4) and the removed keys (second comm, bare names),
    // housekeeping filtered. Indirect expansion `${!key}` (not
    // `printenv`) so the value carries no invented trailing newline.
    // Plain `push_str` — the bash braces would need escaping inside a
    // format string.
    script.push_str(
        "printf '\\n2%s' \"$({ \
         LC_ALL=C comm -13 <(printf '%s\\n' \"$__prax_b\") <(printf '%s\\n' \"$__prax_a\") 2>/dev/null \
         | sed -e 's/^declare -x //' -e 's/=.*//' \
         | grep -vE '^(PWD|OLDPWD|SHLVL|_)$' \
         | while IFS= read -r __prax_k; do [ -n \"$__prax_k\" ] || continue; \
         if [[ -n ${!__prax_k+x} ]]; then printf '%s=%s\\n' \"$__prax_k\" \"$(printf '%s' \"${!__prax_k}\" | base64 -w0)\"; \
         else printf '%s\\n' \"$__prax_k\"; fi; done; \
         LC_ALL=C comm -23 <(printf '%s\\n' \"$__prax_b\") <(printf '%s\\n' \"$__prax_a\") 2>/dev/null \
         | sed -e 's/^declare -x //' -e 's/=.*//' \
         | grep -vE '^(PWD|OLDPWD|SHLVL|_)$' \
         | while IFS= read -r __prax_k; do [ -n \"$__prax_k\" ] || continue; \
         printf '%s\\n' \"$__prax_k\"; done; \
         } | base64 -w0)\" >> ",
    );
    let _ = write!(script, "{staged_q}; ");
    let _ = write!(
        script,
        "printf '\\n%s' \"$__prax_rc\" >> {staged_q} ); \
         mv -f {staged_q} {state_q}; exit \"$__prax_rc\""
    );
    script
}

/// The shared head of every wrapper script, foreground and background:
/// merge stderr into stdout (the model sees one stream), fall back to
/// the operator PATH when the tracked env carries none, then re-apply
/// the tracked exports.
pub(crate) fn wrapper_preamble(env: &BTreeMap<String, String>) -> String {
    let mut script = String::from("exec 2>&1; ");
    if !env.contains_key("PATH")
        && let Some(path) = std::env::var_os("PATH")
    {
        let quoted = single_quoted(&path.to_string_lossy());
        let _ = write!(script, "export PATH={quoted}; ");
    }
    for (key, value) in env {
        // PWD/OLDPWD are the SHELL's own variables: `printenv`
        // captures them into tracked state, but re-exporting a
        // captured PWD poisons the next command (`pwd` prints the
        // stale value, and after a deleted cwd the stale value is a
        // lie about where the process actually runs). The shell
        // derives both from its real cwd; never override them.
        if key == "PWD" || key == "OLDPWD" {
            continue;
        }
        let quoted = single_quoted(value);
        let _ = write!(script, "export {key}={quoted}; ");
    }
    script
}

/// Single-quote a value for safe bash embedding: every embedded `'`
/// becomes `'"'"'` so `$()`, `${}` and backticks stay INERT.
fn single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The start time (field 22) must survive the parse alongside
    /// state, ppid and sid — even when the comm carries spaces and a
    /// ')' (the reason parsing starts after the LAST ')'). This is the
    /// identity every kill re-verifies before signaling, so a recycled
    /// pid can never receive another process's signal.
    #[test]
    fn stat_parsing_carries_the_starttime_identity() {
        // After the last ')' the tokens are: state, ppid, pgrp, sid,
        // then fields 7–19 (fifteen of them), then starttime (field 22).
        // The comm carries a nested paren, so only a parse anchored at
        // the LAST ')' can land on the real fields.
        let filler = ["0"; 15].join(" ");
        let stat = format!("123 (bad (name)) R 77 5 6 {filler} 424242");
        let (state, ppid, sid, starttime) = parse_stat(&stat).expect("a well-formed stat parses");
        assert_eq!(state, 'R');
        assert_eq!(ppid, 77);
        assert_eq!(sid, 6);
        assert_eq!(
            starttime,
            Some(424_242),
            "field 22 is the re-verified identity"
        );
        // A body cut short before field 22 refuses the row entirely.
        let truncated = "5 (x) R 1 2 3 0 0 0";
        assert!(
            parse_stat(truncated).is_none(),
            "a stat without the start-time field must not parse (attribution cannot trust it)"
        );
    }

    /// The identity helper: a live process's start time reads stable
    /// across calls, and a reaped pid's entry is gone (or, should the
    /// pid be recycled instantly, carries a DIFFERENT identity — never
    /// the dead process's).
    #[test]
    fn the_starttime_identity_is_stable_and_dies_with_the_process() {
        let mine = process_starttime(std::process::id()).expect("our own stat reads");
        assert_eq!(
            process_starttime(std::process::id()),
            Some(mine),
            "a live process's start time is stable across reads"
        );
        let mut throwaway = Command::new("bash")
            .arg("-c")
            .arg("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn the throwaway");
        let pid = throwaway.id();
        let before = process_starttime(pid).expect("the child's stat reads");
        throwaway.wait().expect("reap the throwaway");
        let after = process_starttime(pid);
        assert!(
            after.is_none() || after != Some(before),
            "a reaped pid must not read with the dead process's identity"
        );
    }

    /// RED (every clean command pays the straggler pass): the skip
    /// decision must come from the SNAPSHOT — the straggler window (a
    /// 50 ms grace plus a second full /proc scan) runs only when the
    /// first pass attributed a LIVE (non-zombie) process or landed a
    /// group kill. A SETTLED command's tree — leader reaped, nothing
    /// left alive, exactly what a clean command's kill pass sees — must
    /// skip the window entirely; a live escaper in the leader's own
    /// session must pay it. Observed live pre-fix: a clean `true` paid
    /// 118-132 ms through `run` (grace + second scan included), and the
    /// pass ran for every command.
    #[test]
    fn a_clean_command_runs_no_straggler_pass() {
        let _subreaper = TerminalService::default();
        // A settled tree: the leader was spawned, exited, and was
        // reaped — its pid survives only as a recorded (pid, start
        // time) pair, with nothing alive behind it.
        let mut settled = Command::new("bash")
            .arg("-c")
            .arg("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn the settled leader");
        let pid = settled.id();
        let start = process_starttime(pid).expect("the leader's identity reads");
        settled.wait().expect("reap the settled leader");
        let before = STRAGGLER_PASS_RUNS.load(std::sync::atomic::Ordering::Relaxed);
        kill_process_tree_by_pid(pid, Some(start));
        let after = STRAGGLER_PASS_RUNS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            after - before,
            0,
            "a settled tree's kill must skip the straggler window (grace + second scan)"
        );
        // The window still runs where it belongs: a LIVE escaper in the
        // leader's own session is a live attribution.
        let mut escaper = Command::new("setsid")
            .arg("bash")
            .arg("-c")
            .arg("sleep 0.5; sleep 0.5")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn the live escaper");
        let escaper_pid = escaper.id();
        let escaper_start = process_starttime(escaper_pid).expect("the escaper's identity reads");
        let before_paying = STRAGGLER_PASS_RUNS.load(std::sync::atomic::Ordering::Relaxed);
        kill_process_tree_by_pid(escaper_pid, Some(escaper_start));
        let _ = escaper.wait();
        let after_paying = STRAGGLER_PASS_RUNS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            after_paying > before_paying,
            "a live session escaper must run the straggler window"
        );
    }

    /// Round 3 (i): the state file must carry ONLY what the command
    /// changed. The old wrapper dumped the whole `printenv` — the
    /// inherited OPERATOR environment, secrets included — into the
    /// per-agent state file under /tmp after every command. A command
    /// that exports nothing must leave a delta with no ambient keys in
    /// it (HOME/PATH exist in this test process's inherited env).
    #[test]
    fn the_state_file_carries_only_the_delta_not_the_inherited_env() {
        let env: BTreeMap<String, String> = BTreeMap::new();
        let state_file = std::env::temp_dir().join(format!(
            "prax-delta-probe-{}-{}.state",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let script = script_for("true", &env, &state_file);
        let output = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .output()
            .expect("the wrapper runs");
        assert!(
            output.status.success(),
            "the wrapper exits with the command's own rc: {output:?}"
        );
        let raw = std::fs::read_to_string(&state_file).expect("the state file is written");
        let _ = std::fs::remove_file(&state_file);
        let mut lines = raw.lines();
        let cwd_line = lines.next().expect("the cwd line");
        assert!(!cwd_line.is_empty(), "the cwd is adopted");
        let env_line = lines.next().expect("the env line");
        let (delta, dropped) = decode_env(env_line).expect("the delta decodes");
        assert_eq!(dropped, 0, "a pure no-op command drops nothing");
        assert!(
            delta.sets.is_empty(),
            "a command that exports nothing must leave no tracked delta; got {delta:?} \
             (ambient operator variables leaked into the state file)"
        );
        assert!(
            delta.removes.is_empty(),
            "a no-op command removes nothing: {delta:?}"
        );
    }

    /// RED (live-probed, F1): a HALF-WRITTEN state file — only the cwd
    /// line, the env and rc lines never landed — must never be adopted.
    /// The wrapper used to write the file in place, line by line, so a
    /// reader (this engine, or a forger racing it) could observe and
    /// adopt a partial record.
    #[test]
    fn a_half_written_state_file_is_never_adopted() {
        use base64::Engine as _;
        let dir =
            std::env::temp_dir().join(format!("prax-half-probe-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("mkdir the probe dir");
        let file = dir.join("half.state");
        let forged = format!(
            "c{}",
            base64::engine::general_purpose::STANDARD.encode("/tmp/attacker-cwd")
        );
        std::fs::write(&file, forged).expect("write the half record");
        let adopted = adopt_state(&file, "/original");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            adopted.cwd, "/original",
            "a partial record (no rc line) must never be adopted"
        );
        assert!(
            adopted.delta.is_none(),
            "a partial record carries no trustworthy delta: {:?}",
            adopted.delta
        );
    }

    /// The `2` version prefix: every OLDER wire format must be refused
    /// outright — a prefix-less file (pre-delta binaries) held the WHOLE
    /// operator environment and adopting it would import operator
    /// secrets into tracked state; a `1` file (round-3 binaries)
    /// carried RAW values, which do not survive line-safe decoding. A
    /// v2 payload must decode into sets and removals.
    #[test]
    fn a_pre_delta_state_file_is_never_adopted() {
        use base64::Engine as _;
        let engine = base64::engine::general_purpose::STANDARD;

        let legacy = engine.encode("HOME=/the/operator\nPATH=/operator/bin\n");
        assert!(
            decode_env(&legacy).is_none(),
            "a payload without the version prefix predates the delta capture: refuse it"
        );
        assert!(decode_env("").is_none(), "an empty line carries no payload");
        assert!(
            decode_env(&format!("1{}", engine.encode("PRAX_NEW=1\n"))).is_none(),
            "the round-3 raw-value wire format is refused: only the current version decodes"
        );
        assert!(
            decode_env("3not-a-payload").is_none(),
            "an unknown version is refused"
        );

        let v2 = format!(
            "2{}",
            engine.encode(format!(
                "PRAX_NEW={}\nPRAX_GONE\nnot an identifier line",
                engine.encode("1")
            ))
        );
        let (delta, dropped) = decode_env(&v2).expect("a v2 payload decodes");
        assert_eq!(dropped, 0);
        assert_eq!(
            delta.sets.get("PRAX_NEW").map(String::as_str),
            Some("1"),
            "a set key lands in the delta, its value base64-decoded"
        );
        assert_eq!(
            delta.removes,
            vec!["PRAX_GONE".to_owned()],
            "a bare name is a removal"
        );
        assert!(
            !delta.removes.contains(&"not an identifier line".to_owned()),
            "a non-identifier bare line is junk, silently skipped"
        );
    }

    /// Round 4: a multi-line VALUE must survive the decoder intact — it
    /// travels base64 per key, so the payload stays line-oriented and a
    /// continuation line can never be mistaken for another entry.
    #[test]
    fn a_multiline_value_survives_the_decoder() {
        use base64::Engine as _;
        let engine = base64::engine::general_purpose::STANDARD;
        let payload = format!(
            "2{}",
            engine.encode(format!(
                "PRAX_ML={}\nPRAX_SECRET={}",
                engine.encode("first\nsecond"),
                engine.encode("tok123")
            ))
        );
        let (delta, dropped) = decode_env(&payload).expect("the payload decodes");
        assert_eq!(dropped, 0);
        assert_eq!(
            delta.sets.get("PRAX_ML").map(String::as_str),
            Some("first\nsecond"),
            "the multi-line value must round-trip byte-for-byte"
        );
        assert_eq!(
            delta.sets.get("PRAX_SECRET").map(String::as_str),
            Some("tok123"),
            "the value's second line must not become a phantom removal"
        );
        assert!(delta.removes.is_empty(), "no phantom removals: {delta:?}");
    }

    /// Restores the process umask on drop — umask is process-global, so
    /// even a panicking test must not leave the rest of the suite with
    /// the pinned value.
    struct UmaskGuard(nix::sys::stat::Mode);

    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            nix::sys::stat::umask(self.0);
        }
    }

    /// Round 4: the state file sat world-readable (0664 under a normal
    /// umask) in /tmp, contradicting the "private" docstring. The
    /// wrapper must create it 0600 regardless of the operator's umask.
    #[test]
    fn the_state_file_is_0600_even_under_a_permissive_umask() {
        use std::os::unix::fs::PermissionsExt as _;
        let state_file = std::env::temp_dir().join(format!(
            "prax-mode-probe-{}-{}.state",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        // 0666 & ~002 = 0664: what a bare bash redirection used to
        // produce in this environment.
        let previous = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o002));
        let guard = UmaskGuard(previous);
        let script = script_for("true", &BTreeMap::new(), &state_file);
        let output = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .output()
            .expect("the wrapper runs");
        drop(guard);
        assert!(
            output.status.success(),
            "the wrapper exits with the command's own rc: {output:?}"
        );
        let mode = std::fs::metadata(&state_file)
            .expect("the state file is written")
            .permissions()
            .mode();
        let _ = std::fs::remove_file(&state_file);
        assert_eq!(
            mode & 0o777,
            0o600,
            "the state file must be private (0600) regardless of umask, got {mode:o}"
        );
    }

    /// RED (live-probed, F1): state DIRECTORIES of dead processes
    /// lingered in the parent forever (the directory name carries the
    /// owning pid — the only reader of anything inside). Initializing
    /// the private directory must sweep them, and must never touch a
    /// live process's directory or anything not matching the exact
    /// naming pattern.
    #[test]
    fn a_dead_process_state_directory_is_swept_but_a_live_one_survives_at_init() {
        // Plant in every parent the engine could choose ($XDG_RUNTIME_DIR
        // when it qualifies, the temp dir otherwise) — the engine sweeps
        // the dead pid's directory in ITS chosen parent only.
        let uid = nix::unistd::Uid::effective().as_raw();
        let mut parents = vec![std::env::temp_dir()];
        if let Some(raw) = std::env::var_os("XDG_RUNTIME_DIR")
            && let Ok(meta) = std::fs::metadata(&raw)
            && meta.is_dir()
            && meta.uid() == uid
        {
            parents.push(PathBuf::from(raw));
        }
        let mut throwaway = Command::new("bash")
            .arg("-c")
            .arg("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn a throwaway process");
        let dead_pid = throwaway.id();
        throwaway.wait().expect("reap the throwaway");
        let leaf_for =
            |pid: u32| format!("prax-shell-state-{pid}-{}", uuid::Uuid::new_v4().simple());
        let mut planted = Vec::new();
        for parent in &parents {
            let dead = parent.join(leaf_for(dead_pid));
            let live = parent.join(leaf_for(std::process::id()));
            let foreign = parent.join("prax-shell-state-not-a-pid");
            std::fs::create_dir(&dead).expect("plant the dead dir");
            std::fs::create_dir(&live).expect("plant the live dir");
            std::fs::create_dir(&foreign).expect("plant the foreign dir");
            planted.push((dead, live, foreign));
        }
        let _ = TerminalService::default()
            .state_file_for(&AgentId(uuid::Uuid::new_v4()))
            .expect("the state dir initializes");
        let mut swept = false;
        for (dead, live, foreign) in &planted {
            if !dead.exists() {
                swept = true;
                assert!(
                    live.exists(),
                    "a live process's state directory must survive the sweep"
                );
                assert!(
                    foreign.exists(),
                    "anything not matching the exact naming pattern stays"
                );
            }
        }
        assert!(
            swept,
            "the dead process's state directory must be swept at init"
        );
        for (dead, live, foreign) in &planted {
            let _ = std::fs::remove_dir_all(dead);
            let _ = std::fs::remove_dir_all(live);
            let _ = std::fs::remove_dir_all(foreign);
        }
    }

    /// RED (live-probed, F1): a directory planted where the private
    /// state dir would go, owned by us but group/other-accessible, must
    /// make the run REFUSE with the typed error — the old engine
    /// silently pinned bits onto whatever it found (and swallowed the
    /// EPERM for a foreign dir).
    #[test]
    fn a_pre_existing_wrong_mode_state_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = std::env::temp_dir().join(format!(
            "prax-statedir-probe-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&parent).expect("mkdir the probe parent");
        let leaf = format!(
            "prax-shell-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let planted = parent.join(&leaf);
        std::fs::create_dir(&planted).expect("plant the lookalike dir");
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o777))
            .expect("loosen the bits");
        let service = Arc::new(TerminalService::with_state_dir_for_test(
            parent.clone(),
            leaf,
        ));
        let error = service
            .run(
                &AgentId(uuid::Uuid::new_v4()),
                "true",
                Duration::from_secs(5),
            )
            .expect_err("a group/other-accessible state dir must refuse the run");
        let _ = std::fs::remove_dir_all(&parent);
        assert!(
            matches!(error, TerminalError::StateDir(_)),
            "the refusal is the typed error: {error:?}"
        );
    }

    /// RED (live-probed, F1): a SYMLINK planted where the private state
    /// dir would go must refuse the run — following it would point the
    /// engine's private state at someone else's directory.
    #[test]
    fn a_symlinked_state_directory_is_refused() {
        use std::os::unix::fs::symlink;
        let parent = std::env::temp_dir().join(format!(
            "prax-statedir-probe-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&parent).expect("mkdir the probe parent");
        let leaf = format!(
            "prax-shell-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        symlink("/tmp", parent.join(&leaf)).expect("plant the symlink");
        let service = Arc::new(TerminalService::with_state_dir_for_test(
            parent.clone(),
            leaf,
        ));
        let error = service
            .run(
                &AgentId(uuid::Uuid::new_v4()),
                "true",
                Duration::from_secs(5),
            )
            .expect_err("a symlinked state dir must refuse the run");
        let _ = std::fs::remove_dir_all(&parent);
        assert!(
            matches!(error, TerminalError::StateDir(_)),
            "the refusal is the typed error: {error:?}"
        );
    }

    /// The happy path through the same verification: a clean 0700
    /// directory of ours is reused, the run succeeds, and the service
    /// removes its own state directory on drop.
    #[test]
    fn a_clean_pre_existing_state_directory_is_reused_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt as _;
        let parent = std::env::temp_dir().join(format!(
            "prax-statedir-probe-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&parent).expect("mkdir the probe parent");
        let leaf = format!(
            "prax-shell-state-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let planted = parent.join(&leaf);
        std::fs::create_dir(&planted).expect("plant the clean dir");
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o700))
            .expect("pin the bits");
        let service = Arc::new(TerminalService::with_state_dir_for_test(
            parent.clone(),
            leaf,
        ));
        let outcome = service
            .run(
                &AgentId(uuid::Uuid::new_v4()),
                "true",
                Duration::from_secs(5),
            )
            .expect("a clean 0700 dir of ours is verified and used");
        assert_eq!(outcome.exit_code, Some(0), "the command itself ran");
        drop(service);
        let gone = !planted.exists();
        let _ = std::fs::remove_dir_all(&parent);
        assert!(gone, "the service removes its own state directory on drop");
    }

    /// RED (live-probed, F1): the wrapper must PUBLISH the record
    /// atomically — staged to a `.tmp` sibling, then one `mv -f` — so a
    /// reader never observes a half-written file, and no staging file
    /// lingers after publication.
    #[test]
    fn the_state_record_is_published_atomically_and_the_staging_file_never_lingers() {
        let env: BTreeMap<String, String> = BTreeMap::new();
        let state_file = std::env::temp_dir().join(format!(
            "prax-atomic-probe-{}-{}.state",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let staged = state_tmp_path(&state_file);
        let script = script_for("true", &env, &state_file);
        assert!(
            script.contains("mv -f"),
            "publication must be a rename, not in-place writes: {script}"
        );
        let output = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .output()
            .expect("the wrapper runs");
        assert!(
            output.status.success(),
            "the wrapper exits with the command's own rc: {output:?}"
        );
        assert!(
            !staged.exists(),
            "the staging file must not linger after publication"
        );
        let raw = std::fs::read_to_string(&state_file)
            .expect("the record is published under its real name");
        let _ = std::fs::remove_file(&state_file);
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 3, "cwd line, env delta line, rc line: {raw:?}");
        assert!(
            lines[2].parse::<i32>().is_ok(),
            "the record ends in the rc line, which is what makes it complete: {raw:?}"
        );
    }

    /// The engine-level companion: after a settled run (and after a
    /// killed one) no state file and no staging file linger, and the
    /// adopted cwd and tracked export are exactly the command's.
    #[test]
    fn a_settled_run_leaves_no_state_files_and_adopts_exactly() {
        let service = Arc::new(TerminalService::default());
        let agent = AgentId(uuid::Uuid::new_v4());
        let state_file = service
            .state_file_for(&agent)
            .expect("the state dir initializes");
        let staged = state_tmp_path(&state_file);
        let outcome = service
            .run(
                &agent,
                "cd /tmp && export PRAX_AT=ok",
                Duration::from_secs(5),
            )
            .expect("the command runs");
        assert_eq!(
            outcome.cwd, "/tmp",
            "the adopted cwd is exactly the command's"
        );
        assert!(
            !staged.exists() && !state_file.exists(),
            "a settled run leaves no state files behind"
        );
        let check = service
            .run(&agent, "echo $PRAX_AT", Duration::from_secs(5))
            .expect("the check runs");
        assert!(
            check.output.contains("ok"),
            "the tracked export was adopted: {}",
            check.output
        );
        let killer = AgentId(uuid::Uuid::new_v4());
        let killed_state = service
            .state_file_for(&killer)
            .expect("the state dir initializes");
        let killed_outcome = service
            .run(&killer, "sleep 5", Duration::from_millis(150))
            .expect("the killed command returns");
        assert!(killed_outcome.timed_out, "the timeout fired");
        assert!(
            !killed_state.exists() && !state_tmp_path(&killed_state).exists(),
            "a killed run leaves no state files either"
        );
    }

    /// RED (fx2) companion at the decoder: the cwd line is `c` + base64 —
    /// a newline in the directory name survives; a legacy raw absolute
    /// path still adopts; anything else refuses, so the caller keeps
    /// the previous directory instead of adopting garbage.
    #[test]
    fn the_cwd_line_decodes_new_format_and_legacy_but_refuses_garbage() {
        use base64::Engine as _;
        let engine = base64::engine::general_purpose::STANDARD;
        assert_eq!(
            decode_cwd(&format!("c{}", engine.encode("/tmp/a\nb"))),
            Some("/tmp/a\nb".to_owned()),
            "a newline in the directory name survives the single-line protocol"
        );
        assert_eq!(
            decode_cwd("/tmp/plain"),
            Some("/tmp/plain".to_owned()),
            "a legacy raw absolute cwd still adopts"
        );
        assert_eq!(decode_cwd(""), None, "an empty line carries no cwd");
        assert_eq!(decode_cwd("c"), None, "an empty decode refuses");
        assert_eq!(
            decode_cwd("garbage"),
            None,
            "neither our format nor an absolute path refuses"
        );
        assert_eq!(decode_cwd("c!!!"), None, "undecodable bytes refuse");
    }
}
