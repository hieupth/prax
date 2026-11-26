//! The terminal engine: per-agent persistent bash state, bounded output,
//! process-group timeouts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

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
}

/// Output is capped at this many bytes per command (token discipline for
/// the model context).
pub const OUTPUT_BOUND_BYTES: usize = 256 * 1024;

/// The terminal engine (published behind `prax/terminal-executor`): one persistent bash context
/// per agent — the working directory and environment changes (exports
/// AND unsets) survive across commands; each command runs in its own
/// process group so a timeout or a cancellation reaps the whole tree.
///
/// # Backgrounded jobs do NOT survive their command
///
/// The group is reaped on EVERY exit path — timeout, cancellation, or a
/// clean exit. Approved bound-effect decision: a `yes > /dev/null &`
/// behind an exiting leader must not spin CPU forever with no kill path.
/// A job meant to outlive a command belongs in a supervisor, not a bare
/// `&` inside this shell.
pub struct TerminalService {
    agents: Mutex<BTreeMap<String, AgentShell>>,
    output_bound: usize,
    /// Where a fresh agent context starts; `None` means `$HOME` (the
    /// historical default).
    default_cwd: Option<PathBuf>,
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
    /// Red-team RT-1 (critical): sentinels on STDOUT interleaved with
    /// backgrounded children's output and poisoned the adopted cwd
    /// (one `echo x &` bricked the shell forever). State now travels
    /// through a private FILE the script redirects into — stdout is
    /// 100% the model's, nothing to interleave.
    state_file: PathBuf,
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
    /// A terminal engine capping output at `output_bound` bytes.
    #[must_use]
    pub fn new(output_bound: usize) -> Self {
        Self {
            agents: Mutex::new(BTreeMap::new()),
            output_bound,
            default_cwd: None,
        }
    }

    /// Like [`new`](Self::new) with the default output bound, but every
    /// fresh agent context starts in `default_cwd` instead of `$HOME` —
    /// the workspace baseline a coding agent expects.
    #[must_use]
    pub fn with_default_cwd(default_cwd: impl Into<PathBuf>) -> Self {
        Self {
            agents: Mutex::new(BTreeMap::new()),
            output_bound: OUTPUT_BOUND_BYTES,
            default_cwd: Some(default_cwd.into()),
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
                state_file: state_file_for(agent),
            });
        shell.env.insert(key.to_owned(), value.to_owned());
        // Keep the tracked sets disjoint: a set cancels a removal.
        shell.removes.remove(key);
    }

    /// Run one command in the agent's context and update the context
    /// (working directory) from what the command left behind. The command
    /// runs in its own process group; `timeout` reaps the whole group,
    /// and so does the command's own clean exit (see the service docs).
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

        let shell = {
            let mut agents = self.agents.lock().expect("terminal lock poisoned");
            agents
                .entry(agent.0.to_string())
                .or_insert_with(|| AgentShell {
                    cwd: self.initial_cwd(),
                    env: BTreeMap::new(),
                    removes: BTreeSet::new(),
                    state_file: state_file_for(agent),
                })
                .clone()
        };

        let script = script_for(command, &shell.env, &shell.state_file);
        let (mut child, recovered_to) = self.spawn_with_recovery(&script, &shell)?;
        let waited = wait_with_drain(&mut child, timeout, self.output_bound, cancel)?;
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
            (shell.cwd.clone(), None)
        } else {
            let adopted = adopt_state(&shell.state_file, &shell.cwd);
            dropped_env = adopted.dropped_env;
            cwd_dropped = adopted.cwd_dropped;
            (adopted.cwd, adopted.delta)
        };
        let _ = std::fs::remove_file(&shell.state_file);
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

        {
            let mut agents = self.agents.lock().expect("terminal lock poisoned");
            if let Some(shell_state) = agents.get_mut(&agent.0.to_string()) {
                shell_state.cwd.clone_from(&cwd);
                // The captured environment is a DELTA over the tracked
                // state, not a replacement (round-3 fix): merge it, so
                // exports the command never touched — and the operator
                // environment inherited at spawn — stand as they were.
                if let Some(delta) = captured_delta {
                    // Removals land first: a variable whose VALUE this
                    // command changed also appears in the removal list
                    // (its old declare line left the snapshot), and its
                    // new value must win, not nothing. A removal is
                    // also REMEMBERED, so an operator-inherited key
                    // stays gone across spawns (round-4: spawn
                    // re-inherits the operator env, which would undo a
                    // bare `env.remove`); a set clears its removal,
                    // keeping the tracked sets disjoint with `env`
                    // always the winner.
                    for key in delta.removes {
                        shell_state.env.remove(&key);
                        shell_state.removes.insert(key);
                    }
                    for (key, value) in delta.sets {
                        shell_state.removes.remove(&key);
                        shell_state.env.insert(key, value);
                    }
                }
            }
        }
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
    // Give the child its own process group *before exec* — a
    // post-spawn setpgid races the child's exec and loses
    // (EACCES), which would leave timeouts killing nobody.
    //
    // SAFETY: the pre_exec closure performs exactly one async-
    // signal-safe libc call (setpgid) between fork and exec;
    // nothing here allocates or touches thread state.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0)).map_err(std::io::Error::from)
        });
    }
    command.spawn()
}

/// SIGKILL the child's whole process group. ESRCH (nothing left alive in
/// the group) is the normal no-op here, not an error.
fn kill_process_group(child: &std::process::Child) {
    kill_process_group_by_pid(child.id());
}

/// SIGKILL the process group led by `pid` — the kill handle a tracked
/// background task carries instead of its `Child` (the reaper thread
/// owns that). The caller must hold the task's state lock flipped away
/// from `Running` first: an unreaped leader's pid still names its
/// group, so the signal cannot land on a recycled pid.
pub(crate) fn kill_process_group_by_pid(pid: u32) {
    if let Ok(pid) = i32::try_from(pid) {
        let _ = signal::killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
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
            // Reap the whole process group.
            kill_process_group(child);
            let _ = child.wait();
            break None;
        }
        // RT-4: the batch token flipped mid-command — kill the group
        // where it stands and report the run cancelled. Checked AFTER
        // the exit and timeout polls, so a command that already
        // finished keeps its honest outcome and a timeout firing in the
        // same tick still wins the race.
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            cancelled = true;
            kill_process_group(child);
            let _ = child.wait();
            break None;
        }
        drain_available(child, &mut collected, bound, &mut overflowed);
        std::thread::sleep(Duration::from_millis(5));
    };
    // APPROVED: reap on EVERY exit path — a clean leader exit included.
    // Backgrounded grandchildren do not survive their command; ESRCH
    // (group already empty) is the normal no-op.
    kill_process_group(child);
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

/// Read one command's captured state off the private state file. An
/// undecodable cwd line keeps `previous_cwd` — adopting garbage would
/// strand every later spawn (the recovery path would then fire on a
/// directory that never existed).
fn adopt_state(state_file: &std::path::Path, previous_cwd: &str) -> AdoptedState {
    let raw = std::fs::read_to_string(state_file).unwrap_or_default();
    let mut lines = raw.lines();
    let (cwd, cwd_dropped) = match lines.next() {
        Some(line) if !line.is_empty() => match decode_cwd(line) {
            Some(decoded) => (decoded, false),
            None => (previous_cwd.to_owned(), true),
        },
        _ => (previous_cwd.to_owned(), false),
    };
    let (delta, dropped_env) = lines
        .next()
        .and_then(decode_env)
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

/// The private per-agent state file (RT-1 fix): tracked cwd/env/rc
/// travel through here instead of stdout, so a backgrounded child's
/// output can never interleave onto tracked state. The directory is
/// pinned to 0700 (round-4: it sat world-traversable in /tmp,
/// contradicting the "private" docstring) and swept of dead processes'
/// files; the wrapper creates the file itself 0600.
fn state_file_for(agent: &prax_contract::session::AgentId) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("prax-shell-state");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    sweep_stale_state_files(&dir);
    dir.join(format!("{}-{}.state", agent.0.simple(), std::process::id()))
}

/// Remove state files whose writing process is GONE: the filename
/// carries that pid (`{agent}-{pid}.state`) and it is the only reader,
/// so a dead pid makes the file unreachable garbage. Files of live
/// processes — this one included — are never touched, and anything not
/// matching the naming pattern is left alone. Skipped entirely where
/// /proc is unavailable: liveness is undecidable there, and deleting a
/// live session's in-flight file would be the worse failure. (No
/// mtime-based sweep: a long-lived process may legitimately hold a
/// days-old file, which another process's sweep must not delete.)
fn sweep_stale_state_files(dir: &std::path::Path) {
    if !std::path::Path::new("/proc").exists() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = state_file_pid(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if pid == std::process::id() || process_alive(pid) {
            continue;
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

/// The writing pid out of a state-file name, `None` for anything that
/// does not match this engine's exact `{32-hex-agent}-{pid}.state`
/// pattern.
fn state_file_pid(file_name: &str) -> Option<u32> {
    let (agent, rest) = file_name.rsplit_once('-')?;
    let pid = rest.strip_suffix(".state")?;
    if agent.len() != 32 || !agent.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse().ok()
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
    script.push_str("__prax_b=$(declare -px | LC_ALL=C sort) || :; ");
    script.push_str("__prax_rc=0; { ");
    script.push_str(command);
    // A newline (not `;`) before the rc capture: `&`-terminated
    // commands stay syntactically valid.
    script.push_str("\n__prax_rc=$?; }; ");
    script.push_str("__prax_a=$(declare -px | LC_ALL=C sort) || :; ");
    // The file is CREATED here, under a umask scoped to one subshell:
    // 0600 no matter the operator's umask (round-4 fix), while the
    // command itself keeps its operator umask. Later writes append to
    // the existing 0600 file.
    // The cwd travels `c` + base64 (fx2): a directory whose name
    // contains a NEWLINE used to split the state file at the raw
    // newline — the adopted cwd truncated AND that command's env delta
    // (the next physical line) silently dropped. The `$( )` strips any
    // trailing newline base64 might add, keeping the file's line
    // positions exact.
    let _ = write!(
        script,
        "( umask 077; printf 'c%s' \"$(printf '%s' \"$PWD\" | base64 -w0)\" > {state_q} ); "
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
    let _ = write!(script, "{state_q}; ");
    let _ = write!(
        script,
        "printf '\\n%s' \"$__prax_rc\" >> {state_q}; exit \"$__prax_rc\""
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

    /// Round 4: state files of DEAD processes lingered in the state
    /// directory forever (the filename carries the writing pid — the
    /// only reader — so a dead pid makes the file unreachable garbage).
    /// Initializing the directory must sweep them, and must never touch
    /// a live process's file.
    #[test]
    fn a_dead_process_state_file_is_swept_but_a_live_one_survives_at_init() {
        let dir = std::env::temp_dir().join("prax-shell-state");
        let _ = std::fs::create_dir_all(&dir);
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
        let stale = dir.join(format!(
            "{}-{}.state",
            uuid::Uuid::new_v4().simple(),
            dead_pid
        ));
        std::fs::write(&stale, b"stale").expect("write the stale file");
        let _ = state_file_for(&AgentId(uuid::Uuid::new_v4()));
        assert!(
            !stale.exists(),
            "a dead process's state file is swept at init"
        );

        let live = dir.join(format!(
            "{}-{}.state",
            uuid::Uuid::new_v4().simple(),
            std::process::id()
        ));
        std::fs::write(&live, b"live").expect("write the live file");
        let _ = state_file_for(&AgentId(uuid::Uuid::new_v4()));
        assert!(
            live.exists(),
            "a live process's state file must survive the sweep"
        );
        let _ = std::fs::remove_file(&live);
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
