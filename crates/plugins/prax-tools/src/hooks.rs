//! Operator hooks: user shell commands run around every dispatch.
//!
//! `pre_tool` is a veto boundary — a non-zero exit (or a budget kill)
//! refuses the call, fail-closed, with the hook's own output as the
//! reason. `post_tool` only observes: its failures are logged and
//! never alter the settlement. No hooks configured means the dispatch
//! path is untouched.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The hard wall-clock budget for ONE hook run. A hook that hangs is
/// killed at it — a hung `pre_tool` then refuses (fail-closed), a hung
/// `post_tool` logs — so a stuck user script can never stall the
/// executor's dispatch loop.
const HOOK_BUDGET: Duration = Duration::from_secs(10);

/// Cap on hook output that reaches a model-visible refusal reason. A
/// runaway hook must not flood the turn; the cap is generous enough
/// for any real veto message.
const REASON_LIMIT: usize = 2_000;

/// The `[hooks]` configuration: shell command templates run around
/// every tool dispatch, in list order.
///
/// Placeholders in each template expand to the dispatch's facts —
/// `{tool}`, `{session}`, `{args_json}` (the tool arguments as JSON) —
/// each single-quoted, so no value is ever interpreted as shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hooks {
    /// Templates run BEFORE the dispatch; the first non-zero exit (or
    /// budget kill) refuses the call.
    pub pre_tool: Vec<String>,
    /// Templates run AFTER the settlement; failures are logged to
    /// stderr and never alter the outcome.
    pub post_tool: Vec<String>,
}

impl Hooks {
    /// True when neither phase has a template — the dispatch path is
    /// then byte-identical to the hook-less executor.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pre_tool.is_empty() && self.post_tool.is_empty()
    }
}

/// The facts one dispatch hands its hooks.
pub(crate) struct HookFacts<'a> {
    /// The resolved tool's namespaced name (e.g. `builtin/run`).
    pub tool: &'a str,
    /// The session the call settles through.
    pub session: &'a str,
    /// The call's arguments, serialized as JSON.
    pub args_json: &'a str,
}

/// Run the `pre_tool` hooks in order; the first failure refuses the
/// call with the hook's output as the reason.
pub(crate) fn run_pre(hooks: &Hooks, facts: &HookFacts<'_>) -> Option<String> {
    for (index, template) in hooks.pre_tool.iter().enumerate() {
        if let Err(failure) = run_hook(&expand(template, facts)) {
            return Some(format!("pre_tool hook {index} refused the call: {failure}"));
        }
    }
    None
}

/// Run the `post_tool` hooks in order; every failure is logged and the
/// settlement is left alone.
#[expect(
    clippy::print_stderr,
    reason = "post-hook failures are operator-facing diagnostics; they must not touch the settlement"
)]
pub(crate) fn run_post(hooks: &Hooks, facts: &HookFacts<'_>) {
    for (index, template) in hooks.post_tool.iter().enumerate() {
        if let Err(failure) = run_hook(&expand(template, facts)) {
            eprintln!("prax: post_tool hook {index} failed: {failure}");
        }
    }
}

/// Expand one template: `{tool}`, `{session}`, and `{args_json}` become
/// the dispatch's facts, each single-quoted so `$()`, backticks, and
/// embedded quotes stay INERT (the `prax-shell` quoting discipline,
/// replicated — the original is private to that crate).
///
/// `{args_json}` expands LAST: an argument value that happens to
/// contain a placeholder token must not be re-expanded.
fn expand(template: &str, facts: &HookFacts<'_>) -> String {
    let single_quoted = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    template
        .replace("{tool}", &single_quoted(facts.tool))
        .replace("{session}", &single_quoted(facts.session))
        .replace("{args_json}", &single_quoted(facts.args_json))
}

/// Run one expanded command under `bash -c` within [`HOOK_BUDGET`]:
/// `Ok(())` on a zero exit, `Err` with a human-readable failure (the
/// kill reason plus the hook's own output) otherwise.
fn run_hook(command: &str) -> Result<(), String> {
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group: the budget kill must reach the hook's
        // whole tree — a `sleep` under the shell would otherwise
        // survive the shell's death and hold the output pipes open.
        .process_group(0)
        .spawn()
        .map_err(|error| format!("the hook could not spawn: {error}"))?;
    // Dedicated readers drain the pipes while the wait loop polls: a
    // hook that fills the OS pipe buffer must not deadlock against the
    // wait it is supposed to finish.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout = std::thread::spawn(move || drain(stdout_pipe));
    let stderr = std::thread::spawn(move || drain(stderr_pipe));
    let deadline = Instant::now() + HOOK_BUDGET;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(format!("waiting on the hook failed: {error}")),
        }
    };
    // The budget kill lands BEFORE the drain joins: the shell's
    // descendants hold the pipe write-ends, so joining first would wait
    // them out and the kill would come too late to matter. The killer
    // runs OUTSIDE the hook's group (`kill -9 -- -<pgid>`), so it
    // survives to deliver the signal; a hook that exited in the
    // meantime just makes it a harmless no-op.
    if status.is_none() {
        let _ = Command::new("bash")
            .arg("-c")
            .arg(format!("kill -9 -- -{}", child.id()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let output = cap(&format!(
        "{}{}",
        String::from_utf8_lossy(&stdout.join().unwrap_or_default()),
        String::from_utf8_lossy(&stderr.join().unwrap_or_default()),
    ));
    match status {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(format!("the hook failed ({status}); output: {output}")),
        // The budget kill: reap the shell, then refuse (pre) or log
        // (post) with whatever the hook managed to say first.
        None => {
            let _ = child.wait();
            Err(format!(
                "the hook timed out at the {HOOK_BUDGET:?} budget and was killed; \
                 output: {output}"
            ))
        }
    }
}

/// Drain one output pipe to the end; a failed read yields what it got.
fn drain<R: std::io::Read>(mut pipe: Option<R>) -> Vec<u8> {
    let mut buffer = Vec::new();
    if let Some(pipe) = pipe.as_mut() {
        let _ = pipe.read_to_end(&mut buffer);
    }
    buffer
}

/// Trim and cap the hook output that may reach a refusal reason.
fn cap(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= REASON_LIMIT {
        return trimmed.to_owned();
    }
    let mut capped = trimmed.chars().take(REASON_LIMIT).collect::<String>();
    capped.push_str(" …[truncated]");
    capped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quoting discipline: an embedded single quote cannot close
    /// the quoting — the value round-trips through a real shell byte
    /// for byte, and shell metacharacters in it stay inert.
    #[test]
    fn quoting_keeps_hostile_values_inert() {
        let facts = HookFacts {
            tool: "t/count",
            session: "s",
            args_json: "it's \"here\" $(rm -rf ~) `id`",
        };
        let expanded = expand("printf '%s' {args_json}", &facts);
        let output = Command::new("bash")
            .arg("-c")
            .arg(&expanded)
            .stdin(Stdio::null())
            .output()
            .expect("bash runs");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            facts.args_json,
            "the value reached the shell byte-for-byte — nothing executed"
        );
        assert!(output.status.success(), "the inert command succeeds");
    }

    /// Placeholders expand to the dispatch's facts, each single-quoted
    /// in the expanded command.
    #[test]
    fn placeholders_expand_to_the_dispatch_facts() {
        let facts = HookFacts {
            tool: "builtin/run",
            session: "0195-1",
            args_json: "{\"cmd\":\"ls\"}",
        };
        let expanded = expand("log {tool} {session} {args_json}", &facts);
        assert_eq!(
            expanded, "log 'builtin/run' '0195-1' '{\"cmd\":\"ls\"}'",
            "every placeholder becomes one quoted argument"
        );
    }

    /// A zero-exit hook is `Ok(())`; a non-zero exit carries the hook's
    /// output as the failure.
    #[test]
    fn a_zero_exit_passes_and_a_non_zero_exit_names_the_output() {
        assert!(run_hook("true").is_ok(), "a zero exit is not a failure");
        let failure =
            run_hook("echo veto-reason >&2; exit 3").expect_err("a non-zero exit is a failure");
        assert!(
            failure.contains("exit status: 3") && failure.contains("veto-reason"),
            "the failure carries the status and the hook's output: {failure}"
        );
    }
}
