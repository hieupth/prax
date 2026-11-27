//! Terminal behavior: context persistence, isolation, timeouts, bounds.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use prax_contract::session::AgentId;
use prax_contract::tool::CancellationToken;
use prax_shell::terminal::{TerminalOutcome, TerminalService};

fn agent() -> AgentId {
    AgentId(uuid::Uuid::new_v4())
}

#[test]
fn working_directory_persists_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "cd /tmp", Duration::from_secs(5))
        .expect("cd runs");
    let outcome = terminal
        .run(&agent, "pwd", Duration::from_secs(5))
        .expect("pwd runs");
    // The engine may append its own `[prax]` notes after the command's
    // output (capture-drop notes); the persistence claim is about the
    // command's own output, so check the pwd line itself.
    let pwd_line = outcome.output.lines().next().unwrap_or_default();
    assert!(
        pwd_line.trim().ends_with("/tmp"),
        "cwd persisted, got: {}",
        outcome.output
    );
    assert_eq!(outcome.cwd, "/tmp");
}

#[test]
fn tracked_environment_persists_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal.set_env(&agent, "PRAX_NOTE", "42");
    let outcome = terminal
        .run(&agent, "echo $PRAX_NOTE", Duration::from_secs(5))
        .expect("echo runs");
    assert!(outcome.output.contains("42"), "env persisted");
}

#[test]
fn two_agents_keep_isolated_contexts() {
    let terminal = Arc::new(TerminalService::default());
    let first = agent();
    let second = agent();
    terminal
        .run(&first, "cd /tmp", Duration::from_secs(5))
        .expect("first cd");
    let outcome = terminal
        .run(&second, "pwd", Duration::from_secs(5))
        .expect("second pwd");
    assert!(
        !outcome.output.trim().ends_with("/tmp"),
        "agent two must not inherit agent one's cwd, got: {}",
        outcome.output
    );
}

#[test]
fn timeout_kills_the_process_group() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let started = std::time::Instant::now();
    // A unique marker keeps the count OURS: a bare `sleep 30` matches
    // every unrelated watcher on the host (verified: 21 live matches
    // made this check fail on a clean kill).
    let outcome = terminal
        .run(
            &agent,
            "sleep 30 # gkQ7Z & sleep 30 # gkQ7Z",
            Duration::from_millis(300),
        )
        .expect("spawn works");
    assert!(outcome.timed_out, "must report the timeout");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "must not wait out the sleeps"
    );
    // The orphaned `sleep 30 &` must be gone with the group.
    let check = terminal
        .run(
            &agent,
            // Regex avoids matching the checker's own command line.
            "pgrep -c -f 'gkQ7[Z]' || true",
            Duration::from_secs(5),
        )
        .expect("check runs");
    let count: String = check.output.trim().lines().next().unwrap_or("1").to_owned();
    assert_eq!(count, "0", "no stragglers survived the group kill");
}

#[test]
fn output_is_bounded_and_flagged() {
    let terminal = Arc::new(TerminalService::new(1024));
    let agent = agent();
    let outcome: TerminalOutcome = terminal
        .run(&agent, "seq 1 100000", Duration::from_secs(10))
        .expect("runs");
    assert!(outcome.truncated, "must flag truncation");
    assert!(outcome.output.len() <= 2048, "output stays near the bound");
    assert!(outcome.output.contains("[prax] output truncated"));
}

#[test]
fn exported_variables_persist_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "export HT_NOTE=hello-123", Duration::from_secs(5))
        .expect("export runs");
    let outcome = terminal
        .run(&agent, "echo $HT_NOTE", Duration::from_secs(5))
        .expect("echo runs");
    assert!(
        outcome.output.contains("hello-123"),
        "model exports must persist, got: {}",
        outcome.output
    );
}

#[test]
fn nonzero_exit_and_stderr_are_reported() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let outcome = terminal
        .run(&agent, "ls /nonexistent-ht-path", Duration::from_secs(5))
        .expect("runs");
    assert_ne!(
        outcome.exit_code,
        Some(0),
        "the command's own rc must surface"
    );
    assert!(
        outcome.output.contains("No such file"),
        "stderr must be merged into the output, got: {}",
        outcome.output
    );
    assert!(
        !outcome.output.contains("__PRAX"),
        "no sentinel may leak to the model, got: {}",
        outcome.output
    );
}

/// RED-TEAM: a deleted cwd used to brick the session — every later
/// spawn died with ENOENT and nothing could recover it. The engine
/// now restarts from the workspace baseline and says so in the output.
#[test]
fn a_deleted_cwd_recovers_to_the_baseline_instead_of_bricking() {
    let base = std::env::temp_dir().join(format!("prax-shell-recover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir baseline");
    let terminal = Arc::new(TerminalService::with_default_cwd(base.clone()));
    let agent = agent();
    let gone = base.join("gone");
    std::fs::create_dir_all(&gone).expect("mkdir gone");
    let outcome = terminal
        .run(&agent, "cd gone", Duration::from_secs(5))
        .expect("cd runs");
    assert_eq!(outcome.cwd, gone.to_string_lossy(), "cwd moved in");
    std::fs::remove_dir_all(&gone).expect("rm the cwd out from under the agent");
    let outcome = terminal
        .run(&agent, "pwd", Duration::from_secs(5))
        .expect("the NEXT command must not die with ENOENT");
    assert!(
        outcome.output.contains("no longer exists"),
        "the recovery is named in the output: {}",
        outcome.output
    );
    assert_eq!(outcome.exit_code, Some(0), "the command itself succeeded");
    assert_eq!(
        outcome.cwd,
        base.to_string_lossy(),
        "state re-anchored at the baseline"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// RT-4 (critical): `cancel_turn` used to flip the batch token while the
/// shell engine kept running the command to completion — the cancel
/// returned at once yet the turn settled minutes later. `run_cancellable`
/// now kills the process group mid-command and reports the run
/// cancelled.
#[test]
fn cancel_flips_mid_command_and_returns_within_one_second() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let token = CancellationToken::new();
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let runner = scope
            .spawn(|| terminal.run_cancellable(&agent, "sleep 5", Duration::from_secs(30), &token));
        std::thread::sleep(Duration::from_millis(200));
        token.cancel();
        let outcome = runner.join().expect("the run thread").expect("runs");
        assert!(outcome.cancelled, "the mid-flight flip must cancel the run");
        assert!(!outcome.timed_out, "a cancellation is not a timeout");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must return promptly, took {:?}",
            started.elapsed()
        );
    });
}

/// RT-4: a token that flipped BEFORE the spawn means the command never
/// runs at all — not even the side effect it would have had.
#[test]
fn cancel_before_spawn_never_runs_the_command() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let marker = std::env::temp_dir().join(format!(
        "prax-cancel-marker-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let token = CancellationToken::new();
    token.cancel();
    let outcome = terminal
        .run_cancellable(
            &agent,
            &format!("touch {}", marker.display()),
            Duration::from_secs(5),
            &token,
        )
        .expect("a pre-cancelled run still returns an outcome");
    assert!(outcome.cancelled, "the run reports cancelled");
    assert!(
        !marker.exists(),
        "a pre-cancelled token must never spawn the command"
    );
}

/// APPROVED: a command that exits normally used to leave backgrounded
/// grandchildren running forever — `yes > /dev/null & true` spun CPU with
/// no kill path, because the process-group kill existed only in the
/// timeout branch. The engine reaps the whole group on EVERY exit path:
/// backgrounded jobs do not survive their leader (bound-effect over
/// job-keeping).
#[test]
fn backgrounded_grandchild_is_reaped_when_leader_exits() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let marker = format!("prax-grandchild-{}", uuid::Uuid::new_v4().simple());
    // NOTE: no `timeout` wrapper — GNU timeout deliberately moves its
    // child into a NEW process group, which would let the grandchild
    // escape exactly the kill this test exercises. The leader exits
    // instantly; `yes` is the backgrounded grandchild spinning CPU with
    // no kill path of its own.
    let command = format!("yes {marker} > /dev/null & true");
    let outcome = terminal
        .run(&agent, &command, Duration::from_secs(10))
        .expect("the leader runs");
    assert_eq!(outcome.exit_code, Some(0), "the leader exits cleanly");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut alive = process_with_marker_alive(&marker);
    while alive && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        alive = process_with_marker_alive(&marker);
    }
    if alive {
        // Only reachable when the reap is missing: stop the leaked
        // spinner before failing, so a red run leaves nothing behind.
        let _ = Command::new("pkill").arg("-f").arg(&marker).status();
    }
    assert!(
        !alive,
        "a backgrounded grandchild must not outlive its leader's exit"
    );
}

/// RED (live-probed, F2): `setsid` moves a descendant into a NEW session
/// and process group, so a group kill cannot touch it — yet the module
/// docs promise the engine reaps what the command left behind. A setsid
/// escaper backgrounded behind a leader that exits NORMALLY must be dead
/// by the time `run` returns settles (killed via its ancestry, which
/// setsid does not change).
#[test]
fn an_escaper_session_does_not_survive_a_normal_leader_exit() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let marker = format!("PRAX_ESC_NORM_{}", uuid::Uuid::new_v4().simple());
    // The marker rides the escaper BASH's own argv, which must stay
    // alive for the whole window: `bash -c 'sleep 30'` (and any
    // `VAR=1; sleep 30` list) TAIL-EXECS into `sleep`, dropping the
    // marker from every cmdline; waiting on a FIRST sleep keeps the
    // bash — and the marker in its argv — alive while the second runs.
    let command = format!("setsid bash -c '{marker}=1; sleep 30; sleep 30' & sleep 0.2");
    let outcome = terminal
        .run(&agent, &command, Duration::from_secs(10))
        .expect("the leader runs");
    assert_eq!(outcome.exit_code, Some(0), "the leader exits cleanly");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut alive = process_with_marker_alive(&marker);
    while alive && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        alive = process_with_marker_alive(&marker);
    }
    if alive {
        // Only reachable when the tree reap is missing: stop the leaked
        // escaper before failing, so a red run leaves nothing behind.
        let _ = Command::new("pkill").arg("-f").arg(&marker).status();
    }
    assert!(
        !alive,
        "a setsid escaper must not outlive its leader's NORMAL exit"
    );
}

/// RED (live-probed, F2): the same escape behind a TIMEOUT — the group
/// kill reaps the leader and its group, but a setsid escaper sits in a
/// session of its own and must be caught by the tree kill instead.
#[test]
fn an_escaper_session_does_not_survive_a_timeout() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let marker = format!("PRAX_ESC_TIMEOUT_{}", uuid::Uuid::new_v4().simple());
    let outcome = terminal
        .run(
            &agent,
            &format!("setsid bash -c '{marker}=1; sleep 30; sleep 30' & sleep 30"),
            Duration::from_millis(300),
        )
        .expect("spawn works");
    assert!(outcome.timed_out, "must report the timeout");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut alive = process_with_marker_alive(&marker);
    while alive && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        alive = process_with_marker_alive(&marker);
    }
    if alive {
        let _ = Command::new("pkill").arg("-f").arg(&marker).status();
    }
    assert!(
        !alive,
        "a setsid escaper must not survive the timeout kill either"
    );
}

/// Whether any live process command line contains `marker` (a /proc scan,
/// so the check itself never spawns anything that could match).
fn process_with_marker_alive(marker: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        // Cannot inspect the table: assume alive rather than pass vacuously.
        return true;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue; // exited between the listing and the read
        };
        if String::from_utf8_lossy(&cmdline).contains(marker) {
            return true;
        }
    }
    false
}

/// Round 3 (i): the old 128-ENTRY capture cap counted the WHOLE
/// environment — ambient operator variables ate the budget, silently
/// dropping model exports while the drop-note fired on ambient noise.
/// The state file now carries only what the command CHANGED, bounded by
/// payload SIZE, so exporting more variables than the old cap persists
/// in full, across commands, with no drop note.
#[test]
fn exporting_more_than_the_old_cap_persists_in_full() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let outcome = terminal
        .run(
            &agent,
            "for i in $(seq 1 130); do export PRAX_BULK_$i=v$i; done; echo batch exported",
            Duration::from_secs(10),
        )
        .expect("the export batch runs");
    assert!(
        outcome.output.contains("batch exported"),
        "the command itself succeeded: {}",
        outcome.output
    );
    assert!(
        !outcome
            .output
            .contains("tracked variable(s) were dropped at capture"),
        "a pure, small delta must not drop anything: {}",
        outcome.output
    );
    let count = terminal
        .run(
            &agent,
            "env | grep -c '^PRAX_BULK_' || true",
            Duration::from_secs(10),
        )
        .expect("the count runs");
    assert_eq!(
        count.output.trim().lines().next(),
        Some("130"),
        "every export beyond the old cap must persist across commands: {}",
        count.output
    );
}

/// The bounds still bite where they should: a value past the per-entry
/// cap is dropped at capture, and the drop is NAMED — silence would
/// leave the model believing its export survived.
#[test]
fn an_oversized_value_is_still_dropped_and_named() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let outcome = terminal
        .run(
            &agent,
            "export PRAX_HUGE=$(printf 'x%.0s' $(seq 1 9000)); echo done",
            Duration::from_secs(10),
        )
        .expect("the export runs");
    assert!(
        outcome
            .output
            .contains("tracked variable(s) were dropped at capture"),
        "the bound violation must be named in the output: {}",
        outcome.output
    );
    let check = terminal
        .run(&agent, "printenv PRAX_HUGE", Duration::from_secs(5))
        .expect("the check runs");
    assert!(
        !check.output.contains("xxxxx"),
        "an over-cap value must not silently persist: {}",
        check.output
    );
}

/// Regression guard for the delta capture: re-exporting a tracked
/// variable (value-only change) and unsetting one must both persist
/// across commands, exactly as the old whole-environment capture did.
#[test]
fn re_exporting_and_unsetting_persist_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "export PRAX_MUTABLE=one", Duration::from_secs(5))
        .expect("the first export runs");
    terminal
        .run(&agent, "export PRAX_MUTABLE=two", Duration::from_secs(5))
        .expect("the re-export runs");
    let seen = terminal
        .run(&agent, "echo $PRAX_MUTABLE", Duration::from_secs(5))
        .expect("the echo runs");
    assert!(
        seen.output.contains("two"),
        "a re-export must win over the stale tracked value, got: {}",
        seen.output
    );
    terminal
        .run(&agent, "unset PRAX_MUTABLE", Duration::from_secs(5))
        .expect("the unset runs");
    let gone = terminal
        .run(
            &agent,
            "echo \"[${PRAX_MUTABLE:-gone}]\"",
            Duration::from_secs(5),
        )
        .expect("the echo runs");
    assert!(
        gone.output.contains("[gone]"),
        "an unset must persist too, got: {}",
        gone.output
    );
}

/// Round 4: the delta emitter wrote a multi-line value RAW into the
/// line-oriented payload, so decode truncated it at the first newline.
/// Values now travel base64 per key; the export must round-trip
/// byte-for-byte, newline included ("first" + newline + "second" = 12).
#[test]
fn a_multiline_export_persists_intact_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(
            &agent,
            "export PRAX_ML=$'first\\nsecond'",
            Duration::from_secs(5),
        )
        .expect("the export runs");
    let outcome = terminal
        .run(
            &agent,
            "printf '%s' \"$PRAX_ML\" | wc -c",
            Duration::from_secs(5),
        )
        .expect("the count runs");
    assert_eq!(
        outcome.output.trim().lines().next(),
        Some("12"),
        "a multi-line export must persist intact, got: {:?}",
        outcome.output
    );
}

/// Round 4: a multi-line value's continuation lines were decoded as
/// payload lines of their own — a continuation that spelled a tracked
/// variable's name phantom-REMOVED that variable, silently. Exporting a
/// value that merely CONTAINS another tracked key's name must leave
/// that key untouched.
#[test]
fn a_value_spelling_another_tracked_key_no_longer_removes_it() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "export PRAX_SECRET=tok123", Duration::from_secs(5))
        .expect("the first export runs");
    terminal
        .run(
            &agent,
            "export PRAX_TRICKY=$'a\\nPRAX_SECRET'",
            Duration::from_secs(5),
        )
        .expect("the tricky export runs");
    let outcome = terminal
        .run(
            &agent,
            "printf '%s' \"$PRAX_SECRET\"",
            Duration::from_secs(5),
        )
        .expect("the read runs");
    assert!(
        outcome.output.contains("tok123"),
        "a value that names another tracked variable must not remove it, got: {:?}",
        outcome.output
    );
}

/// The empty-string export must keep its empty semantics through the
/// line-safe per-key base64 encoding: empty value = empty base64.
#[test]
fn an_empty_export_still_round_trips_as_empty() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "export PRAX_EMPTY=", Duration::from_secs(5))
        .expect("the export runs");
    let outcome = terminal
        .run(&agent, "echo \"[$PRAX_EMPTY]\"", Duration::from_secs(5))
        .expect("the echo runs");
    assert!(
        outcome.output.contains("[]"),
        "an empty export must stay empty, got: {:?}",
        outcome.output
    );
}

/// Round 4: the delta recorded an unset, but every spawn re-inherits
/// the operator environment, so unsetting an OPERATOR-INHERITED
/// variable made it silently reappear on the next command. The removal
/// must persist.
#[test]
fn unsetting_an_operator_variable_persists_across_commands() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    // HOME is in this test process's — the operator's — environment.
    terminal
        .run(&agent, "unset HOME", Duration::from_secs(5))
        .expect("the unset runs");
    let outcome = terminal
        .run(&agent, "echo \"[${HOME:-gone}]\"", Duration::from_secs(5))
        .expect("the echo runs");
    assert!(
        outcome.output.contains("[gone]"),
        "an unset of an operator-inherited variable must persist, got: {:?}",
        outcome.output
    );
}

/// RT-2 must not regress alongside the tracked-removal change: an
/// operator variable the agent never unset still inherits — the
/// removal set strips only the keys it names.
#[test]
fn an_operator_variable_that_was_never_unset_still_inherits() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    terminal
        .run(&agent, "unset HOME", Duration::from_secs(5))
        .expect("the unset runs");
    let outcome = terminal
        .run(
            &agent,
            "echo \"[${PATH:+operator}]\"",
            Duration::from_secs(5),
        )
        .expect("the echo runs");
    assert!(
        outcome.output.contains("[operator]"),
        "an operator variable that was not unset must still be inherited, got: {:?}",
        outcome.output
    );
}

/// APPROVED: `cwd()` fell back to `$HOME` for an unseen agent while
/// `run`/`set_env` initialize from the configured default — a pre-run
/// read reported `$HOME` even with `with_default_cwd` configured.
#[test]
fn cwd_reports_the_configured_default_before_the_first_run() {
    let base = std::env::temp_dir().join(format!("prax-cwd-default-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir the baseline");
    let terminal = Arc::new(TerminalService::with_default_cwd(base.clone()));
    let unseen = agent();
    assert_eq!(
        terminal.cwd(&unseen),
        base.to_string_lossy(),
        "an unseen agent reports the configured default, not $HOME"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// RED (fx2-allowlist-redact, LOW): a working directory containing a
/// NEWLINE truncated the adopted cwd at the state-file line boundary
/// (the raw `%s`-PWD write split at the newline) AND silently dropped
/// that command's env delta (the second physical line was read as the
/// env payload and refused). The cwd now travels base64-encoded on the
/// state line, so the whole path — newline included — adopts, and
/// exports from that command persist.
#[test]
fn a_working_directory_containing_a_newline_adopts_whole() {
    let terminal = Arc::new(TerminalService::default());
    let agent = agent();
    let first = terminal
        .run(
            &agent,
            "base=$(mktemp -d); d=\"$base/$(printf 'a\\nb')\"; mkdir \"$d\"; \
             cd \"$d\"; pwd; export PRAX_NL_BASE=\"$base\" PRAX_NL_ZZ=in-tact",
            Duration::from_secs(5),
        )
        .expect("the cd into the newline directory runs");
    assert!(
        first.output.contains("a\nb"),
        "pwd ran inside the newline directory: {:?}",
        first.output
    );
    assert!(
        first.cwd.contains("a\nb"),
        "the newline directory is adopted whole, got {:?}",
        first.cwd
    );
    let second = terminal
        .run(&agent, "pwd; echo $PRAX_NL_ZZ", Duration::from_secs(5))
        .expect("the follow-up command runs");
    assert!(
        second.output.contains("a\nb"),
        "the second command still runs inside the newline directory: {:?}",
        second.output
    );
    assert!(
        second.cwd.contains("a\nb"),
        "the newline cwd persists across commands, got {:?}",
        second.cwd
    );
    assert!(
        second.output.contains("in-tact"),
        "an export from the newline-cwd command persists: {:?}",
        second.output
    );
    terminal
        .run(&agent, "rm -rf \"$PRAX_NL_BASE\"", Duration::from_secs(5))
        .expect("cleanup runs");
}
