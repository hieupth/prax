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

/// The sentinel token prefix: each [`AgentShell`](crate::terminal) gets
/// its OWN random suffix (hunt fix — critical: a fixed constant let any
/// command spoof the tracked state with a fake `echo`).
/// Callers never see it — stripped from output before return.
fn sentinel_token() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("__PRAX_{}_", &hex[..12])
}

/// The terminal service (`prax/terminal`): one persistent bash context
/// per agent — working directory and exported variables survive across
/// commands; each command runs in its own process group so a timeout can
/// reap the whole tree.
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
    /// This context's own sentinels (spoof-resistance).
    sentinels: Sentinels,
}

/// The three per-context sentinel strings.
#[derive(Debug, Clone)]
struct Sentinels {
    cwd: String,
    env: String,
    rc: String,
}

impl Sentinels {
    fn fresh() -> Self {
        Self {
            cwd: format!("{}CWD", sentinel_token()),
            env: format!("{}ENV", sentinel_token()),
            rc: format!("{}RC", sentinel_token()),
        }
    }
}

impl std::fmt::Debug for TerminalService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalService")
            .field("output_bound", &self.output_bound)
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for TerminalService {
    const NAME: &'static str = <prax_contract::service::Terminal as cordis_core::Service>::NAME;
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

    /// The agent's current working directory (or the home default).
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
            .map_or_else(Self::home_default, |shell| shell.cwd.clone())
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
                sentinels: Sentinels::fresh(),
            });
        shell.env.insert(key.to_owned(), value.to_owned());
    }

    /// Run one command in the agent's context and update the context
    /// (working directory) from what the command left behind. The command
    /// runs in its own process group; `timeout` reaps the whole group.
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
        let shell = {
            let mut agents = self.agents.lock().expect("terminal lock poisoned");
            agents
                .entry(agent.0.to_string())
                .or_insert_with(|| AgentShell {
                    cwd: self.initial_cwd(),
                    env: BTreeMap::new(),
                    sentinels: Sentinels::fresh(),
                })
                .clone()
        };

        // `exec 2>&1` merges stderr into stdout (the model sees one
        // stream); prefix exports for tracked variables; run the
        // command; then sentinels carry the final directory, the whole
        // exported environment (base64, single line), and the command's
        // own exit code — which becomes the script's exit code, so the
        // process status IS the command's status (the sentinel printfs
        // must not swallow it).
        //
        // ATTACKS fixed here (hunt): (a) env values were re-injected
        // with Rust Debug quoting, which leaves `$()` and backticks
        // LIVE inside double quotes — values are now single-quoted
        // with proper escaping; (b) a command ending in `&` produced
        // the bash syntax error `&;` — the command is followed by a
        // newline so `&` terminates cleanly; (c) env_clear stripped
        // bash's own default PATH — the parent's PATH is inherited
        // unless the tracked env overrides it.
        let mut script = String::from("exec 2>&1; ");
        if !shell.env.contains_key("PATH")
            && let Some(path) = std::env::var_os("PATH")
        {
            let quoted = single_quoted(&path.to_string_lossy());
            let _ = write!(script, "export PATH={quoted}; ");
        }
        for (key, value) in &shell.env {
            let quoted = single_quoted(value);
            let _ = write!(script, "export {key}={quoted}; ");
        }
        let sent = &shell.sentinels;
        script.push_str("__prax_rc=0; { ");
        script.push_str(command);
        // A newline (not `;`) between the command and the rc capture:
        // `&`-terminated commands stay syntactically valid (`&;` is a
        // bash syntax error). The rc is captured INSIDE the braces —
        // a `true` after the braces would reset `$?` to 0 and hide the
        // command's own status.
        script.push_str("\n__prax_rc=$?; }; ");
        let _ = write!(
            script,
            "printf '\n{cwd_sent}%s' \"$PWD\"; printf '\n{env_sent}%s' \"$(printenv | base64 -w0)\"; printf '\n{rc_sent}%s' \"$__prax_rc\"; exit \"$__prax_rc\"",
            cwd_sent = sent.cwd,
            env_sent = sent.env,
            rc_sent = sent.rc
        );

        let mut command = Command::new("bash");
        command
            .arg("-c")
            .arg(&script)
            .current_dir(&shell.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .env_clear()
            .envs(&shell.env);
        // Give the child its own process group *before exec* — a post-
        // spawn setpgid races the child's exec and loses (EACCES), which
        // would leave timeouts killing nobody.
        //
        // SAFETY: the pre_exec closure performs exactly one async-signal-
        // safe libc call (setpgid) between fork and exec; nothing here
        // allocates or touches thread state.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0))
                    .map_err(std::io::Error::from)
            });
        }
        let mut child = command
            .spawn()
            .map_err(|error| TerminalError::Spawn(error.to_string()))?;
        let waited = wait_with_drain(&mut child, timeout, self.output_bound)?;
        let (exit_code, collected, timed_out, overflowed) = (
            waited.exit_code,
            waited.collected,
            waited.timed_out,
            waited.overflowed,
        );

        // The sliding window already holds at most `output_bound` bytes.
        let mut output = String::from_utf8_lossy(&collected).into_owned();
        let truncated = overflowed;
        // ATTACK (hunt, critical): on a TIMED-OUT command bash dies
        // before printing its own sentinels, so whatever markers the
        // captured output contains are ATTACKER-CONTROLLED (any command
        // can echo a fake sentinel). Adoption is skipped entirely on
        // timeout; the previous state stands.
        let sent = &shell.sentinels;
        let (cwd, captured_env) = if timed_out {
            (shell.cwd.clone(), None)
        } else {
            (
                extract_marker(&output, &sent.cwd).unwrap_or_else(|| shell.cwd.clone()),
                extract_marker(&output, &sent.env).and_then(|encoded| decode_env(&encoded)),
            )
        };
        strip_sentinels(&mut output, sent);
        if timed_out {
            output.push_str("\n[prax] killed by timeout");
        }
        if truncated {
            output.push_str("\n[prax] output truncated");
        }

        {
            let mut agents = self.agents.lock().expect("terminal lock poisoned");
            if let Some(shell_state) = agents.get_mut(&agent.0.to_string()) {
                shell_state.cwd.clone_from(&cwd);
                if let Some(env) = captured_env {
                    shell_state.env = env;
                }
            }
        }
        Ok(TerminalOutcome {
            output,
            exit_code,
            timed_out,
            truncated,
            cwd,
        })
    }

    fn home_default() -> String {
        std::env::var("HOME").unwrap_or_else(|_| ".".to_owned())
    }
}

/// What one `wait_with_drain` produced — named fields, because two bare
/// bools in a positional tuple invite silent swaps at the call site.
struct Waited {
    /// The command's own exit code (`None` when the timeout killed it).
    exit_code: Option<i32>,
    /// The sliding output window (at most `bound` bytes, the tail).
    collected: Vec<u8>,
    /// Whether the timeout killed the process group.
    timed_out: bool,
    /// Whether bytes were dropped once the window filled.
    overflowed: bool,
}

/// Wait for `child` to exit (killing the process group at `timeout`),
/// draining stdout into a sliding window as it arrives so the pipe
/// never blocks the child.
///
/// # Errors
///
/// [`TerminalError::Wait`] when the wait itself fails.
fn wait_with_drain(
    child: &mut std::process::Child,
    timeout: Duration,
    bound: usize,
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
            if let Ok(pid) = i32::try_from(child.id()) {
                let _ = signal::killpg(Pid::from_raw(pid), Signal::SIGKILL);
            }
            let _ = child.wait();
            break None;
        }
        drain_available(child, &mut collected, bound, &mut overflowed);
        std::thread::sleep(Duration::from_millis(5));
    };
    drain_available(child, &mut collected, bound, &mut overflowed);
    let _ = child.wait();
    Ok(Waited {
        exit_code,
        collected,
        timed_out,
        overflowed,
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

/// The single-line value after `marker`, up to the next newline.
fn extract_marker(output: &str, marker: &str) -> Option<String> {
    let position = output.rfind(marker)?;
    let rest = &output[position + marker.len()..];
    let end = rest.find('\n').unwrap_or(rest.len());
    let value = rest[..end].trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

/// Decode the captured environment (base64 of `KEY=VALUE` lines), with
/// sane bounds so a chatty command cannot balloon agent state.
fn decode_env(encoded: &str) -> Option<BTreeMap<String, String>> {
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim().as_bytes())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let mut env = BTreeMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.is_empty() || key.len() > 256 || value.len() > 8192 || env.len() >= 128 {
            continue;
        }
        env.insert(key.to_owned(), value.to_owned());
    }
    Some(env)
}

/// Remove every sentinel line and everything after the first one.
fn strip_sentinels(output: &mut String, sent: &Sentinels) {
    let Some(cut) = [&sent.cwd, &sent.env, &sent.rc]
        .iter()
        .filter_map(|marker| output.rfind(marker.as_str()))
        .min()
    else {
        return;
    };
    let line_start = output[..cut].rfind('\n').unwrap_or(cut);
    output.truncate(line_start);
}

/// Single-quote a value for safe bash embedding: every embedded `'`
/// becomes `'"'"'` so `$()`, `${}` and backticks stay INERT.
fn single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
