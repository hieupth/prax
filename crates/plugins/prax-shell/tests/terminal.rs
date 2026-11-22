//! Terminal behavior: context persistence, isolation, timeouts, bounds.

use std::sync::Arc;
use std::time::Duration;

use prax_contract::session::AgentId;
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
    assert!(
        outcome.output.trim().ends_with("/tmp"),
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
    let outcome = terminal
        .run(&agent, "sleep 30 & sleep 30", Duration::from_millis(300))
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
            "pgrep -c -f 'sleep 3[0]' || true",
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
