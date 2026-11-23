//! The terminal engine: per-agent persistent bash state, bounded output,
//! process-group timeouts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::fd::AsRawFd as _;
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
/// per agent — working directory and exported variables survive across
/// commands; each command runs in its own process group so a timeout or
/// a cancellation reaps the whole tree.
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

#[derive(Debug, Clone)]
struct AgentShell {
    cwd: String,
    env: BTreeMap<String, String>,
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
                state_file: state_file_for(agent),
            });
        shell.env.insert(key.to_owned(), value.to_owned());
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
        let (cwd, captured_delta) = if timed_out || cancelled {
            (shell.cwd.clone(), None)
        } else {
            let raw = std::fs::read_to_string(&shell.state_file).unwrap_or_default();
            let mut lines = raw.lines();
            let cwd = lines
                .next()
                .filter(|s| !s.is_empty())
                .map_or_else(|| shell.cwd.clone(), str::to_owned);
            let delta = lines.next().and_then(|line| {
                let (delta, dropped) = decode_env(line)?;
                dropped_env = dropped;
                Some(delta)
            });
            (cwd, delta)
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
                    // new value must win, not nothing.
                    for key in delta.removes {
                        shell_state.env.remove(&key);
                    }
                    shell_state.env.extend(delta.sets);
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
        match spawn_shell(script, &shell.cwd, &shell.env) {
            Ok(child) => Ok((child, None)),
            Err(_) if !std::path::Path::new(&shell.cwd).exists() => {
                let child = spawn_shell(script, &self.initial_cwd(), &shell.env)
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
/// tracked environment overlaid on the operator's.
///
/// # Errors
///
/// The underlying `spawn` failure, verbatim.
fn spawn_shell(
    script: &str,
    cwd: &str,
    env: &BTreeMap<String, String>,
) -> Result<std::process::Child, std::io::Error> {
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(script)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        // RT-2 (red-team, critical ×5 reports): env_clear
        // stripped the operator env (HOME, CC, cargo linker
        // vars...) and every in-agent build died with "linker
        // cc not found". Inherit the operator env; tracked
        // exports overlay it.
        .envs(env);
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
    if let Ok(pid) = i32::try_from(child.id()) {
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
    if let Some(stdout) = child.stdout.as_ref() {
        let fd = stdout.as_raw_fd();
        let _ = nix::fcntl::fcntl(
            fd,
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        );
    }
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

/// Read whatever stdout bytes are available without blocking.
/// Drain the nonblocking pipe into a sliding window: keep reading (so
/// the child never blocks on a full pipe) but retain only the last
/// `bound` bytes — the tail, where the sentinels live. Sets `overflowed`
/// the first time bytes are dropped.
fn drain_available(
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

/// A variable name bash can export: a C identifier (the export
/// attribute only ever attaches to these, so delta keys and removal
/// names are identifiers; anything else in the payload is junk from a
/// multiline value's continuation and is skipped).
fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(first) if first == '_' || first.is_ascii_alphabetic())
        && chars.all(|rest| rest == '_' || rest.is_ascii_alphanumeric())
}

/// Decode the captured delta (a `1` prefix, then base64 of `KEY=VALUE`
/// lines for sets and bare-name lines for removals), under the
/// per-entry key/value bounds and the payload-size budget. Returns the
/// delta AND how many entries were dropped at the bounds — the caller
/// names the drops, because silence would leave the model believing
/// its exports survived. `None` refuses the payload outright: no
/// prefix (a file written by a pre-delta binary, which held the whole
/// operator environment and must never merge into tracked state) or
/// undecodable bytes.
fn decode_env(encoded: &str) -> Option<(EnvDelta, usize)> {
    use base64::Engine as _;
    let payload = encoded.trim().strip_prefix('1')?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(payload.as_bytes())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let mut delta = EnvDelta::default();
    let mut used = 0_usize;
    let mut dropped = 0_usize;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            // A bare name: the command removed the variable (or left it
            // exported but valueless — nothing tracked to keep).
            if is_valid_env_key(line) {
                delta.removes.push(line.to_owned());
            }
            continue;
        };
        if !is_valid_env_key(key)
            || key.len() > 256
            || value.len() > 8192
            || used + key.len() + value.len() + 2 > DELTA_PAYLOAD_BOUND_BYTES
        {
            dropped += 1;
            continue;
        }
        used += key.len() + value.len() + 2;
        delta.sets.insert(key.to_owned(), value.to_owned());
    }
    Some((delta, dropped))
}

/// The private per-agent state file (RT-1 fix): tracked cwd/env/rc
/// travel through here instead of stdout, so a backgrounded child's
/// output can never interleave onto tracked state.
fn state_file_for(agent: &prax_contract::session::AgentId) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("prax-shell-state");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{}-{}.state", agent.0.simple(), std::process::id()))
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
/// old entry cap.
fn script_for(
    command: &str,
    env: &BTreeMap<String, String>,
    state_file: &std::path::Path,
) -> String {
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
    let _ = write!(script, "printf '%s' \"$PWD\" > {state_q}; ");
    // The delta payload: a `1` version prefix, then base64 of the
    // changed keys (first comm: added or value-changed) and the removed
    // keys (second comm), housekeeping filtered. Plain `push_str` —
    // the bash braces would need escaping inside a format string.
    script.push_str(
        "printf '\\n1%s' \"$({ \
         LC_ALL=C comm -13 <(printf '%s\\n' \"$__prax_b\") <(printf '%s\\n' \"$__prax_a\") 2>/dev/null \
         | sed -e 's/^declare -x //' -e 's/=.*//' \
         | grep -vE '^(PWD|OLDPWD|SHLVL|_)$' \
         | while IFS= read -r __prax_k; do [ -n \"$__prax_k\" ] || continue; \
         if [[ -n ${!__prax_k+x} ]]; then printf '%s=' \"$__prax_k\"; printenv \"$__prax_k\"; \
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

    /// The `1` version prefix: a state file written by a pre-delta
    /// binary held the WHOLE operator environment; adopting it would
    /// import operator secrets into tracked state. It must be refused,
    /// and a v1 payload must decode into sets and removals.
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
            decode_env("2not-a-payload").is_none(),
            "an unknown version is refused"
        );

        let v1 = format!(
            "1{}",
            engine.encode("PRAX_NEW=1\nPRAX_GONE\nnot an identifier line")
        );
        let (delta, dropped) = decode_env(&v1).expect("a v1 payload decodes");
        assert_eq!(dropped, 0);
        assert_eq!(
            delta.sets.get("PRAX_NEW").map(String::as_str),
            Some("1"),
            "a set key lands in the delta"
        );
        assert_eq!(
            delta.removes,
            vec!["PRAX_GONE".to_owned()],
            "a bare name is a removal"
        );
        assert!(
            !delta.removes.contains(&"not an identifier line".to_owned()),
            "a non-identifier bare line is junk (a multiline value's continuation), silently skipped"
        );
    }
}
