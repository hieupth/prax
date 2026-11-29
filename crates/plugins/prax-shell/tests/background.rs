//! Background-task registry behavior: the immediate return, the
//! streaming tail, the whole-group kill, context sharing without state
//! write-back, eviction at the cap, and the engine-lifetime kill.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use prax_contract::background::{BackgroundRegistry, BackgroundSpawnFailure, BackgroundTaskStatus};
use prax_contract::session::AgentId;
use prax_shell::background::{BackgroundTaskRegistry, TASK_CAP};
use prax_shell::terminal::TerminalService;

fn agent() -> AgentId {
    AgentId(uuid::Uuid::new_v4())
}

fn registry() -> Arc<dyn BackgroundRegistry> {
    Arc::new(BackgroundTaskRegistry::new(Arc::new(
        TerminalService::default(),
    )))
}

/// The live-process count matching `pattern`, from this test process
/// (pgrep's own command line never matches: the pattern writes one
/// character as a bracket class).
fn live_matches(pattern: &str) -> usize {
    let output = Command::new("pgrep")
        .arg("-c")
        .arg("-f")
        .arg(pattern)
        .output()
        .expect("pgrep runs");
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().parse().unwrap_or(0)
}

/// Poll `check` until it passes or `deadline` passes; the reaper polls
/// at 5 ms, so a few hundred ms is plenty for a local process.
fn until(deadline: Duration, mut check: impl FnMut() -> bool, what: &str) {
    let started = Instant::now();
    while !check() {
        assert!(
            started.elapsed() < deadline,
            "never {what} within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// RED (pc6): `run_in_background` parity at the engine seam — the spawn
/// returns the task id IMMEDIATELY (no budget applies) while the task
/// keeps running, observed as Running.
#[test]
fn a_spawn_returns_the_task_id_immediately_and_the_task_runs_on() {
    let registry = registry();
    let task_agent = agent();
    let started = Instant::now();
    let task_id = registry
        .spawn(&task_agent, "sleep 5")
        .expect("the task spawns");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the spawn must return immediately, took {:?}",
        started.elapsed()
    );
    let snapshot = registry
        .snapshot(&task_agent, &task_id)
        .expect("the task is tracked");
    assert_eq!(snapshot.task_id, task_id);
    assert_eq!(
        snapshot.status,
        BackgroundTaskStatus::Running,
        "a fresh task is observed running: {snapshot:?}"
    );
    registry.kill(&task_agent, &task_id);
}

/// RED (pc6): the tail streams while the task runs, and the natural
/// exit lands as Completed with the command's own exit code.
#[test]
fn the_tail_streams_and_the_exit_code_lands() {
    let registry = registry();
    let task_agent = agent();
    let task_id = registry
        .spawn(&task_agent, "sleep 0.3; echo bgtail-MK9")
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .output
                .contains("bgtail-MK9")
        },
        "see the marker in the tail",
    );
    until(
        Duration::from_secs(10),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .status
                == BackgroundTaskStatus::Completed { exit_code: Some(0) }
        },
        "observe the task complete with exit 0",
    );
}

/// RED (pc6): the tail is a bounded RING — a chatty task keeps only the
/// last bytes, flags the drop, and can never balloon the registry.
#[test]
fn the_tail_is_bounded_and_flags_the_drop() {
    let registry = registry();
    let task_agent = agent();
    let task_id = registry
        .spawn(&task_agent, "seq 1 100000")
        .expect("the task spawns");
    until(
        Duration::from_secs(15),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .status
                != BackgroundTaskStatus::Running
        },
        "observe the task finish",
    );
    let snapshot = registry.snapshot(&task_agent, &task_id).expect("tracked");
    assert!(
        snapshot.output.len() <= 256 * 1024 + 128,
        "the tail stays at the bound: {} bytes",
        snapshot.output.len()
    );
    assert!(
        snapshot.output.contains("[prax] output truncated"),
        "the drop is flagged, never silent: {snapshot:?}"
    );
    assert!(
        snapshot.output.contains("100000"),
        "the LAST lines survive (a tail, not a head): {snapshot:?}"
    );
}

/// RED (pc6): the kill stops the WHOLE process group — the wrapper bash
/// AND its running children — verified with pgrep like the foreground
/// group-kill test, under a unique marker. The shape matters twice: the
/// sleeps background BEFORE the trailing comment (a `#` would swallow a
/// semicolon list into one comment), and `wait` keeps the bash alive so
/// the marker — carried in the SCRIPT TEXT, which is the bash's argv —
/// stays pgrep-visible. `sleep 317` is an unusual duration whose argv
/// only this test runs, so counting it proves the child sleeps died
/// with the group, not just the bash.
#[test]
fn kill_stops_the_whole_process_group() {
    let registry = registry();
    let task_agent = agent();
    // A unique marker keeps the count OURS (a bare `sleep 30` matches
    // every unrelated watcher on the host); the bracket class keeps
    // pgrep from matching its own command line.
    let marker = format!("bkill-{}", uuid::Uuid::new_v4().simple());
    let task_id = registry
        .spawn(
            &task_agent,
            &format!("sleep 317 & sleep 317 & wait # {marker}X"),
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) >= 1 && live_matches("sleep 317") >= 1,
        "see the group's bash and its sleep children come up",
    );
    let snapshot = registry
        .kill(&task_agent, &task_id)
        .expect("our own task kills");
    assert_eq!(snapshot.status, BackgroundTaskStatus::Killed);
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) == 0 && live_matches("sleep 317") == 0,
        "reap the bash AND its sleep children (the whole group)",
    );
}

/// RED (live-probed, F2): a task command that escapes its own process
/// group (`setsid ...`) used to survive `kill` — the kill is a `killpg`
/// and the escaper sits in a session of its own. The kill must reap the
/// task's whole descendant tree, ancestry not session membership.
#[test]
fn an_escaper_session_does_not_survive_a_background_kill() {
    let registry = registry();
    let task_agent = agent();
    let marker = format!("PRAX_ESC_BG_{}", uuid::Uuid::new_v4().simple());
    // The `sleep 317 & wait` keeps the leader (the tracked group's bash)
    // alive so the kill path is exercised while the task is Running; the
    // setsid'd bash is the escapee the group kill cannot reach. The
    // marker text also sits in the tracked task bash's script, so the
    // kill is armed only after a short settle that outlasts the escaper's
    // fork (a few ms), and the post-kill check requires the marker GONE —
    // pre-fix that can only mean the escaper survived.
    let task_id = registry
        .spawn(
            &task_agent,
            &format!("setsid bash -c '{marker}=1; sleep 30; sleep 30' & sleep 317 & wait"),
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || live_matches(&marker) >= 1 && live_matches("sleep 317") >= 1,
        "see the task and its escaper come up",
    );
    std::thread::sleep(Duration::from_millis(200));
    let snapshot = registry
        .kill(&task_agent, &task_id)
        .expect("our own task kills");
    assert_eq!(snapshot.status, BackgroundTaskStatus::Killed);
    until(
        Duration::from_secs(10),
        || live_matches(&marker) == 0 && live_matches("sleep 317") == 0,
        "reap the setsid escaper with the task",
    );
}

/// RED (pc6): an already-finished task kills as a no-op and its
/// finished snapshot stands — idempotence, never a spurious error.
#[test]
fn killing_a_finished_task_is_a_noop_that_reports_the_finish() {
    let registry = registry();
    let task_agent = agent();
    let task_id = registry
        .spawn(&task_agent, "true")
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .status
                != BackgroundTaskStatus::Running
        },
        "observe the task finish",
    );
    let snapshot = registry.kill(&task_agent, &task_id).expect("tracked");
    assert_eq!(
        snapshot.status,
        BackgroundTaskStatus::Completed { exit_code: Some(0) },
        "the kill must not overwrite the observed finish: {snapshot:?}"
    );
}

/// RED (pc6): a task runs in the agent's shell context (cwd and
/// tracked exports) but never writes tracked state back — a task that
/// moves or exports must leave the foreground context exactly as it
/// stood.
#[test]
fn a_task_shares_the_context_but_never_writes_it_back() {
    let engine = Arc::new(TerminalService::default());
    let registry: Arc<dyn BackgroundRegistry> =
        Arc::new(BackgroundTaskRegistry::new(Arc::clone(&engine)));
    let task_agent = agent();
    engine
        .run(
            &task_agent,
            "cd /tmp && export BGCTX=hello-42",
            Duration::from_secs(5),
        )
        .expect("the foreground command runs");
    // The task starts in the agent's context (prints it first), then
    // mutates its own copy: a new cwd and a new tracked export. None of
    // it may flow back.
    let task_id = registry
        .spawn(
            &task_agent,
            "pwd; echo $BGCTX; cd / && export BGTASK=leaked-99",
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || {
            let snapshot = registry.snapshot(&task_agent, &task_id).expect("tracked");
            snapshot.status != BackgroundTaskStatus::Running
                && snapshot.output.contains("/tmp")
                && snapshot.output.contains("hello-42")
        },
        "see the task's context-shared output",
    );
    // The foreground context stands: the tracked state never adopted
    // anything from the task — its export is unknown, the agent's own
    // export persists, and its cwd is where the foreground left it.
    let after = engine
        .run(
            &task_agent,
            "echo ${BGTASK-unset}; echo $BGCTX; pwd",
            Duration::from_secs(5),
        )
        .expect("the foreground check runs");
    assert!(
        after.output.contains("unset"),
        "the task must not write tracked exports back: {}",
        after.output
    );
    assert!(
        after.output.contains("hello-42"),
        "the agent's own export persists: {}",
        after.output
    );
    assert!(
        after.output.trim().ends_with("/tmp"),
        "the foreground cwd stands, untouched by the task: {}",
        after.output
    );
}

/// RED (pc6): another agent cannot see or kill a task it does not own
/// — a foreign id must be indistinguishable from a nonexistent one.
#[test]
fn a_foreign_agent_cannot_see_or_kill_another_agents_task() {
    let registry = registry();
    let owner = agent();
    let stranger = agent();
    let task_id = registry.spawn(&owner, "sleep 5").expect("the task spawns");
    assert!(
        registry.snapshot(&stranger, &task_id).is_none(),
        "a foreign snapshot is None, not the task's state"
    );
    assert!(
        registry.kill(&stranger, &task_id).is_none(),
        "a foreign kill is None, never the group kill"
    );
    assert!(
        registry.snapshot(&owner, &task_id).is_some(),
        "the owner still sees its own task"
    );
    registry.kill(&owner, &task_id);
}

/// RED (pc6): the cap evicts the OLDEST finished task — finished tails
/// stay until eviction, and eviction never drops a running task.
#[test]
fn the_cap_evicts_the_oldest_finished_task() {
    let registry = registry();
    let task_agent = agent();
    for _ in 0..TASK_CAP {
        registry
            .spawn(&task_agent, "true")
            .expect("the task spawns");
    }
    until(
        Duration::from_secs(15),
        || {
            (1..=TASK_CAP).all(|id| {
                registry
                    .snapshot(&task_agent, &format!("bg-{id}"))
                    .expect("tracked")
                    .status
                    != BackgroundTaskStatus::Running
            })
        },
        "see all held tasks finish",
    );
    registry
        .spawn(&task_agent, "true")
        .expect("a spawn at the cap evicts the oldest finished task");
    assert!(
        registry.snapshot(&task_agent, "bg-1").is_none(),
        "the oldest finished task was evicted"
    );
    assert!(
        registry.snapshot(&task_agent, "bg-2").is_some(),
        "only the oldest finished task was evicted"
    );
    assert!(
        registry
            .snapshot(&task_agent, &format!("bg-{}", TASK_CAP + 1))
            .is_some(),
        "the new task is tracked"
    );
}

/// RED (pc6): when every held task is still running, nothing may be
/// evicted and the spawn refuses with the honest reason — a dev server
/// fleet is a capacity fact, not a silent queue drop.
#[test]
fn a_spawn_when_every_task_is_running_refuses_with_the_cap() {
    let registry = registry();
    let task_agent = agent();
    let mut tasks = Vec::new();
    for _ in 0..TASK_CAP {
        tasks.push(
            registry
                .spawn(&task_agent, "sleep 30")
                .expect("the task spawns"),
        );
    }
    match registry.spawn(&task_agent, "sleep 30") {
        Err(BackgroundSpawnFailure::Full(cap)) => assert_eq!(cap, TASK_CAP),
        other => panic!("expected the honest full-registry refusal, got {other:?}"),
    }
    for task_id in tasks {
        registry.kill(&task_agent, &task_id);
    }
}

/// RED (pc6): dropping the registry kills every running group — prax
/// exit must not leave dev servers spinning with no kill path (the
/// approved bound-effect decision, now with a tracked task's lifetime).
#[test]
fn dropping_the_registry_kills_the_running_groups() {
    let marker = format!("bdrop-{}", uuid::Uuid::new_v4().simple());
    let task_agent = agent();
    let registry = registry();
    registry
        .spawn(
            &task_agent,
            &format!("sleep 318 & sleep 318 & wait # {marker}X"),
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) >= 1 && live_matches("sleep 318") >= 1,
        "see the group's bash and its sleep child come up",
    );
    drop(registry);
    until(
        Duration::from_secs(10),
        || live_matches(&format!("{marker}[X]")) == 0 && live_matches("sleep 318") == 0,
        "reap the whole group at registry drop",
    );
}

/// RED (live-probed, F-parity-r3): a COMPLETED task's detached
/// descendant outlives the registry drop — the drop used to kill only
/// `Running` tasks, so an orphaned subshell of a finished task spun on
/// until some unrelated later command happened to sweep it. The drop
/// must sweep every recorded task SESSION, finished tasks included.
#[test]
fn dropping_the_registry_kills_a_completed_tasks_detached_descendant() {
    let marker = format!("PRAX_BGDONE_{}", uuid::Uuid::new_v4().simple());
    let task_agent = agent();
    let registry = registry();
    // The wrapper bash forks a subshell (which inherits the marker via
    // the bash argv), disowns it, and exits — the task lands Completed
    // while the subshell stays alive, reparented to prax with the dead
    // wrapper's session id.
    let task_id = registry
        .spawn(
            &task_agent,
            &format!("{marker}=1; ( sleep 30; sleep 30 ) & disown; exit"),
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .status
                != BackgroundTaskStatus::Running
        },
        "observe the task complete",
    );
    until(
        Duration::from_secs(10),
        || live_matches(&marker) >= 1,
        "see the detached descendant outlive its completed task",
    );
    drop(registry);
    let mut alive = live_matches(&marker) > 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        alive = live_matches(&marker) > 0;
    }
    if alive {
        // Only reachable when the drop sweep is missing: stop the leaked
        // descendant before failing, so a red run leaves nothing behind.
        let _ = Command::new("pkill").arg("-f").arg(&marker).status();
    }
    assert!(
        !alive,
        "a completed task's detached descendant must die at registry drop"
    );
}

/// RED (two stacks in one process — the trace-proven flake): a sibling
/// engine's kill pass adopted and killed this registry's held task's
/// detached descendant the moment the task completed. The session of a
/// task the registry still holds — finished tasks included — is the
/// registry's own record; another stack's sweep has no business with its
/// descendant. Only this registry's own release (kill, eviction, drop)
/// sweeps it, each after its own kill pass.
#[test]
fn another_engines_sweep_leaves_a_held_tasks_detached_descendant_alive() {
    let marker = format!("PRAX_HELD_{}", uuid::Uuid::new_v4().simple());
    let task_agent = agent();
    let registry = registry();
    let task_id = registry
        .spawn(
            &task_agent,
            &format!("{marker}=1; ( sleep 30; sleep 30 ) & disown; exit"),
        )
        .expect("the task spawns");
    until(
        Duration::from_secs(10),
        || {
            registry
                .snapshot(&task_agent, &task_id)
                .expect("tracked")
                .status
                != BackgroundTaskStatus::Running
        },
        "observe the task complete",
    );
    until(
        Duration::from_secs(10),
        || live_matches(&marker) >= 1,
        "see the detached descendant outlive its completed task",
    );
    // A SECOND engine in the same process — the shape every boot test
    // and prax-user-sim hosts. Its command's exit sweep is exactly the
    // foreign pass the trace showed adopting the descendant.
    let bystander = Arc::new(TerminalService::default());
    let outcome = bystander
        .run(&agent(), "true", Duration::from_secs(5))
        .expect("the bystander command runs");
    assert_eq!(outcome.exit_code, Some(0), "the bystander command ran");
    assert!(
        live_matches(&marker) >= 1,
        "another engine's sweep must leave a held task's detached descendant \
         alive — the registry still holds the task"
    );
    // This registry's own release still reaches it: the drop sweeps
    // every recorded session, finished tasks included.
    drop(registry);
    let mut alive = live_matches(&marker) > 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        alive = live_matches(&marker) > 0;
    }
    if alive {
        // Only reachable when the drop sweep is missing: stop the leaked
        // descendant before failing, so a red run leaves nothing behind.
        let _ = Command::new("pkill").arg("-f").arg(&marker).status();
    }
    assert!(
        !alive,
        "the holding registry's own drop must still reap the descendant"
    );
}
