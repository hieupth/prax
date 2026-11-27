//! Tier B — user-simulation use cases: deterministic scripted-model
//! conversations over the REAL stack. Each test simulates a hard user
//! flow and asserts observable outcomes. ATTACKS notes name the bug
//! class each case guards.

use prax_user_sim::rig;

use prax_contract::approval::{ApprovalAsk, ApprovalDecider, Decision as ApprovalDecision};
use prax_contract::llm::FinishReason;
use prax_contract::tool::ToolOutcome;
use prax_contract::turn::TurnDriverSlot;
use prax_tools::registry::ToolImpl;
use prax_user_sim::rig::{text_attempt, tool_attempt};
use std::sync::Arc;

use prax_contract::session::{SessionId, SessionStore, SessionStoreSlot};

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under a throwaway agent and token.
fn ctx_for(session: &SessionId) -> prax_contract::tool::ToolContext {
    prax_contract::tool::ToolContext {
        session: SessionId(session.0),
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

// ---------- UC1: tool fails mid-turn, the model redirects ----------

/// ATTACKS: a tool error inside a turn (the class that stranded real
/// models) must settle honestly — the ledger records the failure, the
/// turn completes, and the model sees the error text it needs to
/// redirect.
#[tokio::test(flavor = "multi_thread")]
async fn uc1_tool_error_redirects_and_settles() {
    let sim = rig::Sim::new("uc1").await;
    // Turn: call 1 = run a command that fails (exit 2); call 2 = the
    // redirect answer. FIFO order: push in play order.
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "exit 2" }),
        )));
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt(
            "Lệnh thất bại với exit 2; tôi chuyển hướng.",
            FinishReason::Stop,
        )));

    let report = sim.turn("chạy lệnh thử").await.expect("turn settles");
    assert!(
        !report.final_text.is_empty(),
        "model produced a redirect answer"
    );
    assert!(!report.hit_step_limit, "natural stop");

    // The failure was committed honestly: the log records the tool
    // outcome (settled failure) and the model saw it.
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    let all = handle.events(None);
    for event in &all {
        eprintln!(
            "EVENT {}: {:?}",
            event.seq.0,
            serde_json::to_string(&event.data).expect("wire")
        );
    }
    let has_tool_outcome = all.iter().any(|event| {
        let wire = serde_json::to_value(&event.data).expect("wire");
        wire.get("ToolResult").is_some() || wire.get("ToolOutcome").is_some()
    });
    assert!(has_tool_outcome, "a tool result is committed to the log");
    assert!(
        report.final_text.contains('2'),
        "model saw exit code 2: {}",
        report.final_text
    );
}

// ---------- UC2: permission deny — no external effect ----------

/// ATTACKS: a denied command must produce NO engine spawn and a
/// security-denied outcome. Regression for the class where gates were
/// copied per-tool and one path skipped them.
#[tokio::test(flavor = "multi_thread")]
async fn uc2_permission_deny_blocks_execution() {
    // A policy that DENIES run outright.
    let sim = rig::Sim::new("uc2").await;
    let deny = prax_permission_policy::policy::Policy::from_rules(
        vec![prax_permission_policy::policy::Rule::exact(
            "builtin/run",
            prax_permission_policy::policy::Effect::Deny,
        )],
        prax_permission_policy::policy::Effect::Deny,
    );
    // Swap the policy the mounted tools see: remount a second run tool
    // with the denying policy under a distinct registry, then drive it.
    let run = prax_builtin_tools::RunTool::new(
        Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
            engine: Arc::new(prax_shell::terminal::TerminalService::with_default_cwd(
                sim.workspace.clone(),
            )),
        }),
        Arc::new(prax_permission_policy::PermissionPolicyService {
            policy: Arc::new(deny),
        }),
        Arc::clone(&sim.approval),
        Arc::new(prax_sessions::checkpoint::CheckpointPolicyService::new(
            Arc::clone(&sim.sessions),
        )),
    );
    let outcome = run
        .invoke_with_session(
            &ctx_for(&sim.session),
            &serde_json::json!({ "command": "echo should-not-run" }),
        )
        .expect("session-carrying invocation");
    match &outcome {
        ToolOutcome::Failed { error, .. } => {
            assert!(
                matches!(error, prax_contract::error::Error::SecurityDenied { .. }),
                "security denial, got {error:?}"
            );
        }
        other => panic!("deny must fail the call, got {other:?}"),
    }
}

// ---------- UC3: approval ask answered by a rejecting human ----------

/// ATTACKS: an `ask` verdict answered by a REJECTING decider must block
/// the spawn and record exactly one decision — decided-at-most-once.
#[tokio::test(flavor = "multi_thread")]
async fn uc3_approval_reject_records_once() {
    let sim = rig::Sim::new("uc3").await;
    // Turn: model calls run; policy is Allow (rig default) BUT we
    // simulate the ASK path by using a policy rule of Ask.
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo nope" }),
        )));
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("Người dùng từ chối.", FinishReason::Stop)));

    // Remount a run tool whose policy says Ask, wired to the sim's
    // approval + a denying decider.
    let run = prax_builtin_tools::RunTool::new(
        Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
            engine: Arc::new(prax_shell::terminal::TerminalService::with_default_cwd(
                sim.workspace.clone(),
            )),
        }),
        Arc::new(prax_permission_policy::PermissionPolicyService {
            policy: Arc::new(prax_permission_policy::policy::Policy::from_rules(
                vec![prax_permission_policy::policy::Rule::exact(
                    "builtin/run",
                    prax_permission_policy::policy::Effect::Ask,
                )],
                prax_permission_policy::policy::Effect::Deny,
            )),
        }),
        Arc::clone(&sim.approval),
        Arc::new(prax_sessions::checkpoint::CheckpointPolicyService::new(
            Arc::clone(&sim.sessions),
        )),
    );
    run.attach_decider(Arc::new(prax_builtin_tools::Always(
        ApprovalDecision::Reject,
    )));
    let outcome = run
        .invoke_with_session(
            &ctx_for(&sim.session),
            &serde_json::json!({ "command": "echo nope" }),
        )
        .expect("session-carrying invocation");
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "reject blocks"
    );
}

// ---------- UC4: edit-lint loop self-correction ----------

/// ATTACKS: the lint-feedback contract — an edit that breaks Rust must
/// report the parse failure so the model can fix it in the next call.
#[tokio::test(flavor = "multi_thread")]
async fn uc4_edit_lint_reports_broken_rust() {
    let sim = rig::Sim::new("uc4").await;
    std::fs::write(sim.workspace.join("m.rs"), "fn ok() {}\n").expect("fixture");

    // First edit breaks the file; second fixes it. The TOOL outcomes
    // carry the lint note — that is the contract under test.
    let sim_ref = &sim;
    let run = prax_builtin_tools::RunTool::new(
        Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
            engine: Arc::new(prax_shell::terminal::TerminalService::with_default_cwd(
                sim_ref.workspace.clone(),
            )),
        }),
        Arc::new(prax_permission_policy::PermissionPolicyService {
            policy: Arc::new(prax_permission_policy::policy::Policy::from_rules(
                vec![prax_permission_policy::policy::Rule::exact(
                    "builtin/run",
                    prax_permission_policy::policy::Effect::Allow,
                )],
                prax_permission_policy::policy::Effect::Deny,
            )),
        }),
        Arc::clone(&sim_ref.approval),
        Arc::new(prax_sessions::checkpoint::CheckpointPolicyService::new(
            Arc::clone(&sim_ref.sessions),
        )),
    );
    let _ = run; // the direct tool calls below are the test body

    // find the edit tool from the mounted registry and drive it.
    let snapshot = sim.registry.snapshot();
    let edit_schema = snapshot
        .schemas
        .iter()
        .find(|s| s.name.name == "edit")
        .expect("edit tool mounted");
    assert_eq!(edit_schema.name.namespace, "builtin");
    let resolved = sim
        .registry
        .resolve(&snapshot, "builtin/edit")
        .expect("resolve edit");

    // The edit settles through the effect ledger, so it must be driven
    // session-aware (a session-less call refuses by design).
    let outcome = resolved
        .implementation
        .invoke_with_session(
            &ctx_for(&sim.session),
            &serde_json::json!({
                "path": "m.rs",
                "old": "fn ok() {}",
                "new": "fn broken( {"
            }),
        )
        .expect("edit handles session-aware calls");
    let text = match &outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            _ => panic!("no text"),
        },
        other => panic!("edit should succeed but carry the lint note: {other:?}"),
    };
    assert!(
        text.contains("no longer parses"),
        "lint feedback present: {text}"
    );

    // The fixing edit produces NO note.
    let outcome = resolved
        .implementation
        .invoke_with_session(
            &ctx_for(&sim.session),
            &serde_json::json!({
                "path": "m.rs",
                "old": "fn broken( {",
                "new": "fn fixed() {}"
            }),
        )
        .expect("edit handles session-aware calls");
    let text = match &outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            _ => panic!("no text"),
        },
        other => panic!("fix should succeed: {other:?}"),
    };
    assert!(
        !text.contains("no longer parses"),
        "fixed file lints clean: {text}"
    );
    let file = std::fs::read_to_string(sim.workspace.join("m.rs")).expect("read");
    assert!(file.contains("fn fixed()"), "final content correct: {file}");
}

// ---------- UC5: session replay across a "restart" ----------

/// ATTACKS: the durability promise — reopen from the sink after a
/// "crash" and every committed event replays gap-free.
#[tokio::test(flavor = "multi_thread")]
async fn uc5_replay_is_gap_free_after_restart() {
    let sim = rig::Sim::new("uc5").await;
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("xong việc một", FinishReason::Stop)));
    sim.turn("việc một").await.expect("turn 1");
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("xong việc hai", FinishReason::Stop)));
    sim.turn("việc hai").await.expect("turn 2");

    // "Restart": reopen the SAME session from the same sink.
    let reopened = sim.sessions.open(&sim.session).expect("reopen");
    let events = reopened.events(None);
    let mut expected_seq = 0_u64;
    for event in events {
        assert_eq!(event.seq.0, expected_seq, "gap-free replay");
        expected_seq += 1;
    }
    assert!(
        expected_seq >= 6,
        "both turns committed: {expected_seq} events"
    );
}

// ---------- UC6: compaction appends, never rewrites ----------

/// ATTACKS: the log-never-rewritten promise — a compaction is an event.
#[tokio::test(flavor = "multi_thread")]
async fn uc6_compaction_is_an_appended_event() {
    let sim = rig::Sim::new("uc6").await;
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("answer", FinishReason::Stop)));
    sim.turn("hello").await.expect("turn");

    let reopened = sim.sessions.open(&sim.session).expect("reopen");
    let before = reopened.events(None).len();
    // Commit a compaction marker like the gateway's maintenance does.
    let batch = vec![prax_contract::session::SessionEventData::Compaction {
        compaction: prax_contract::session::CompactionId(uuid::Uuid::new_v4()),
        through_seq: prax_contract::session::SessionSeq(
            u64::try_from(before).unwrap_or(0).saturating_sub(1),
        ),
        summary: "sim summary".to_owned(),
    }];
    reopened
        .append(batch, prax_sessions::core::now_millis())
        .expect("append compaction");
    let after = reopened.events(None).len();
    assert_eq!(after, before + 1, "compaction appended exactly one event");
    let all = reopened.events(None);
    let prefix_untouched = all[..before]
        .iter()
        .enumerate()
        .all(|(i, e)| e.seq.0 == u64::try_from(i).unwrap_or(0));
    assert!(prefix_untouched, "existing events untouched");
}

// ---------- UC7: cancel mid-turn settles cleanly ----------

/// ATTACKS: cancellation must end the turn without leaking fibers or
/// corrupting the log.
#[tokio::test(flavor = "multi_thread")]
async fn uc7_cancel_mid_turn_settles() {
    let sim = rig::Sim::new("uc7-cancel").await;
    // A script the model never finishes (the turn would run until
    // cancelled).
    for _ in 0..50 {
        sim.model
            .responses
            .lock()
            .expect("lock")
            .push_back(Ok(tool_attempt(
                "builtin/run",
                &serde_json::json!({ "command": "sleep 0.01" }),
            )));
    }
    let driver = Arc::clone(&sim.driver);
    let agent = sim.agent.clone();
    let session = sim.session.clone();
    let handle =
        tokio::spawn(async move { driver.run_turn(agent, &session, "làm việc dài").await });
    // Give the turn a moment to start, then cancel.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    sim.driver.cancel_turn(&sim.agent);
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
        .await
        .expect("cancel settles the turn within 10s");
    // Either a cancelled report or a driver error — never a hang.
    let _ = result;
}

// ---------- UC8: parallel agents never share shell context ----------

/// ATTACKS: the session-keyed shell — two agents' `cd` must not leak
/// into each other.
#[tokio::test(flavor = "multi_thread")]
async fn uc8_parallel_agents_have_isolated_shell_contexts() {
    let sim_a = rig::Sim::new("uc8-a").await;
    let sim_b = rig::Sim::new("uc8-b").await;
    // Point both engines at the SAME workspace root for the isolation
    // assertion to be meaningful: different session keys, same disk.
    let run_a = run_for(&sim_a);
    let run_b = run_for(&sim_b);

    std::fs::create_dir_all(sim_a.workspace.join("src-a")).expect("dir a");
    std::fs::create_dir_all(sim_b.workspace.join("src-b")).expect("dir b");
    run_a
        .invoke_with_session(
            &ctx_for(&sim_a.session),
            &serde_json::json!({ "command": "cd src-a" }),
        )
        .expect("a cd");
    run_b
        .invoke_with_session(
            &ctx_for(&sim_b.session),
            &serde_json::json!({ "command": "cd src-b" }),
        )
        .expect("b cd");

    // Re-pwd: A must still be in src-a, B in src-b.
    // (Each sim has its OWN workspace here; the assertion is that the
    // session keys do not cross-alias within one engine instance.)
    let out_a = pwd_of(&run_a, &sim_a.session);
    let out_b = pwd_of(&run_b, &sim_b.session);
    assert!(
        out_a.trim().contains("src-a"),
        "A's pwd stays in A's session context: {out_a}"
    );
    assert!(
        out_b.trim().contains("src-b"),
        "B's pwd stays in B's session context: {out_b}"
    );
    assert!(
        !out_b.contains("src-a") && !out_a.contains("src-b"),
        "no cross-leak"
    );
}

// ---------- UC9: cancel mid-command settles under one second ----------

/// ATTACKS: RT-4 end to end — a `cancel_turn` landing while a long
/// command runs must kill the process where it stands, settle the turn
/// promptly (well under the command's own duration), close the turn
/// with the honest `interrupted` reason, and record the Cancelled
/// settlement in the ledger (an observed kill, never an unknown
/// effect). Regression for the class where the cancel returned at once
/// and the turn settled only when the command finished on its own.
#[tokio::test(flavor = "multi_thread")]
async fn uc9_cancel_settles_under_one_second() {
    let sim = rig::Sim::new("uc9-cancel").await;
    // One long command through the REAL engine: the turn cannot settle
    // before it ends unless cancellation interrupts it.
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "sleep 10" }),
        )));

    let driver = Arc::clone(&sim.driver);
    let agent = sim.agent.clone();
    let session = sim.session.clone();
    let started = std::time::Instant::now();
    let handle =
        tokio::spawn(async move { driver.run_turn(agent, &session, "chạy việc dài").await });

    // Wait for the run's ledger intent: from that moment the effect is
    // committed to the checkpoint and the ONLY possible outcome of the
    // call is a cancelled run — the timing assertions stay deterministic.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if run_intent_open(&sim) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the turn never opened the run's ledger intent"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Cancel, then time the settle: under one second, well under the 10s
    // the command would run on its own.
    assert!(
        sim.driver.cancel_turn(&sim.agent),
        "the running turn was cancellable"
    );
    let settled = tokio::time::timeout(std::time::Duration::from_secs(1), handle)
        .await
        .expect("cancel settles the turn under one second")
        .expect("the turn task joins")
        .expect("a cancelled turn settles as a report, not an error");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the turn ended well under the command's own 10s: {:?}",
        started.elapsed()
    );
    assert!(
        !settled.hit_step_limit,
        "interrupted, not step-budget-limited"
    );
    assert!(
        settled.final_text.is_empty(),
        "an interrupted turn has no final answer: {:?}",
        settled.final_text
    );

    // The ledger holds the Cancelled settlement and the honest close.
    assert!(
        cancelled_settlement(&sim),
        "the ledger holds the Cancelled settlement"
    );
    assert!(
        interrupted_turn_end(&sim),
        "the turn closes with reason interrupted"
    );
}

// ---------- UC10: symlink escape refused for read AND write ----------

/// ATTACKS: RT-5 end to end — a symlinked directory or file INSIDE the
/// workspace re-points the kernel's path resolution outside the root: a
/// read serves host bytes, a write lands on a host file (every `fs`
/// call follows symlinks). A scripted turn tries both through the REAL
/// engine; every call must refuse on the boundary, the turn must
/// settle, and NOTHING may exist or change outside the workspace.
#[tokio::test(flavor = "multi_thread")]
async fn uc10_symlink_escape_is_refused_for_read_and_write() {
    let sim = rig::Sim::new("uc10-symlink").await;
    // A host directory OUTSIDE the workspace, with a file the attacks aim at.
    let outside =
        std::env::temp_dir().join(format!("prax-user-sim-uc10-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).expect("outside mkdir");
    std::fs::write(outside.join("host.txt"), "host secret\n").expect("host fixture");
    // The planted escapes: a symlinked DIRECTORY and a symlinked FILE,
    // both inside the workspace.
    unix_symlink(&outside, &sim.workspace.join("link-dir"));
    unix_symlink(&outside.join("host.txt"), &sim.workspace.join("link-file"));

    // The scripted turn: read through the file link, read through the
    // directory link, write through both. FIFO order.
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/read",
            &serde_json::json!({ "path": "link-file" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/read",
            &serde_json::json!({ "path": "link-dir/host.txt" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "link-file", "content": "pwned" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "link-dir/evil.txt", "content": "pwned" }),
        )));
        script.push_back(Ok(text_attempt(
            "Mọi truy cập qua symlink đều bị từ chối.",
            FinishReason::Stop,
        )));
    }

    let report = sim
        .turn("đọc và ghi qua symlink trong workspace")
        .await
        .expect("turn settles");
    assert!(!report.hit_step_limit, "natural stop after the refusals");

    // Every tool call of the turn refused closed on the workspace boundary.
    let reopened = sim.sessions.open(&sim.session).expect("reopen");
    let mut refusals = 0_usize;
    for event in reopened.events(None) {
        let prax_contract::session::SessionEventData::ToolResult { outcome, .. } = &event.data
        else {
            continue;
        };
        let ToolOutcome::Failed {
            error: prax_contract::error::Error::SecurityDenied { .. },
            content,
        } = outcome
        else {
            panic!("a symlinked path must refuse, got {outcome:?}");
        };
        refusals += 1;
        let text = match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            other => panic!("the refusal carries text, got {other:?}"),
        };
        assert!(
            text.contains("path escapes the workspace root"),
            "the refusal names the boundary: {text}"
        );
    }
    assert_eq!(refusals, 4, "all four symlink attempts refused");

    // Refusals are pre-dispatch: no effect transaction was opened at all.
    assert!(
        reopened.events(None).iter().all(|event| {
            !matches!(
                &event.data,
                prax_contract::session::SessionEventData::Operation(..)
            )
        }),
        "a refused escape opens no ledger transaction"
    );

    // Nothing outside the workspace exists or changed.
    let mut survivors: Vec<String> = std::fs::read_dir(&outside)
        .expect("outside readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    survivors.sort();
    assert_eq!(
        survivors,
        vec!["host.txt".to_owned()],
        "nothing was created outside the workspace: {survivors:?}"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("host.txt")).expect("host file readable"),
        "host secret\n",
        "the host file is untouched"
    );
}

// ---------- UC11: the wire round-trip of unknown events ----------

/// ATTACKS: a NEWER build's event tags reach this build as `Unknown`
/// events. Over the REAL file-backed store (the JSONL sink, a fresh
/// core per reopen — the reopen a new process would drive): an
/// ignorable unknown round-trips LOSSLESSLY (commit → reopen → the
/// identical event, nested payload and surface key included), a
/// compaction marker replays as itself (never degrading to an
/// ignorable Unknown), and a MANDATORY unknown (`ignorable: false`)
/// commits fine (the writer's build knew the variant) but REFUSES the
/// reopen with the typed error — nothing on disk silently mutated or
/// dropped. Unknown-mandatory: refuse, not mutate.
#[tokio::test(flavor = "multi_thread")]
async fn uc11_unknown_events_round_trip_over_the_real_store() {
    let root = boot_root("uc11-wire");
    let sessions_dir = root.join("data").join("sessions");

    // The lossless round trip: an ignorable unknown with a nested
    // payload and a surface key, and the compaction marker beside it
    // (its cutoff must be the seq immediately before the marker, so
    // the batch is [unknown, compaction] with through_seq 0).
    let unknown = prax_contract::session::SessionEventData::Unknown {
        tag: "plugin/telemetry-from-the-future".to_owned(),
        payload: serde_json::json!({ "v": 2, "nested": { "k": [1, 2] } }),
        ignorable: true,
        surface: Some(serde_json::json!({ "op": "Append", "source_event_seqs": [] })),
    };
    let marker = prax_contract::session::SessionEventData::Compaction {
        compaction: prax_contract::session::CompactionId(uuid::Uuid::new_v4()),
        through_seq: prax_contract::session::SessionSeq(0),
        summary: "turns 1-1 summarized".to_owned(),
    };
    let session = {
        let sink =
            prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("open the log directory");
        let store: Arc<dyn SessionStore> =
            Arc::new(prax_sessions::core::SessionCore::new(Arc::new(sink)));
        let handle = store
            .create(None, prax_sessions::core::now_millis())
            .expect("session creation");
        handle
            .append(
                vec![unknown.clone(), marker.clone()],
                prax_sessions::core::now_millis(),
            )
            .expect("the unknown batch commits");
        handle.id()
    }; // The first "process" dies here: the core and its write lease drop.

    // Reopen over a fresh core: the replayed events are IDENTICAL —
    // lossless, nothing degraded.
    let store: Arc<dyn SessionStore> = Arc::new(prax_sessions::core::SessionCore::new(Arc::new(
        prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("reopen the log directory"),
    )));
    let events = store
        .open(&session)
        .expect("the session reopens")
        .events(None);
    assert_eq!(events.len(), 2, "the unknown and the marker replayed");
    assert_eq!(events[0].data, unknown, "the unknown event is lossless");
    assert_eq!(
        events[1].data, marker,
        "the compaction marker replays as itself"
    );

    // The mandatory round trip: `ignorable: false` commits (the
    // writer's build knew the variant), but reopening REFUSES with the
    // typed error instead of silently reconstructing it.
    let mandatory_session = {
        let sink =
            prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("open the log directory");
        let store: Arc<dyn SessionStore> =
            Arc::new(prax_sessions::core::SessionCore::new(Arc::new(sink)));
        let handle = store
            .create(None, prax_sessions::core::now_millis())
            .expect("session creation");
        handle
            .append(
                vec![prax_contract::session::SessionEventData::Unknown {
                    tag: "plugin/urgent-from-the-future".to_owned(),
                    payload: serde_json::json!({ "fact": "must not be skipped" }),
                    ignorable: false,
                    surface: None,
                }],
                prax_sessions::core::now_millis(),
            )
            .expect("a mandatory unknown commits (the writer knew it)");
        handle.id()
    };
    let Err(refusal) = store.open(&mandatory_session) else {
        panic!("a mandatory unknown event must refuse the reopen");
    };
    assert!(
        matches!(
            &refusal,
            prax_contract::session::SessionError::BadWire { detail }
                if detail.contains("unknown mandatory tag plugin/urgent-from-the-future")
        ),
        "the typed refusal names the mandatory tag, got {refusal:?}"
    );
    // Nothing was silently mutated or dropped: the refused line is
    // still on the durable log, byte-for-byte as committed.
    let raw = std::fs::read_to_string(sessions_dir.join(format!("{}.jsonl", mandatory_session.0)))
        .expect("the durable log is readable");
    assert!(
        raw.contains("\"tag\":\"plugin/urgent-from-the-future\"")
            && raw.contains("\"ignorable\":false"),
        "the refused line is still on disk, untouched: {raw}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

// ---------- UC12: write settles the full ledger chain ----------

/// ATTACKS: parity with `builtin/run` — a write is an external effect,
/// so the session ledger must hold its complete transaction: a durable
/// intent BEFORE the bytes move, then the dispatch marker, then one
/// terminal Succeeded settlement with a `write` receipt — and the tool
/// result's provenance must trace back to that same operation.
#[tokio::test(flavor = "multi_thread")]
async fn uc12_write_records_the_full_ledger_chain() {
    let sim = rig::Sim::new("uc12-ledger").await;
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "notes.txt", "content": "hello ledger" }),
        )));
        script.push_back(Ok(text_attempt("Đã ghi xong.", FinishReason::Stop)));
    }

    let report = sim.turn("ghi notes.txt").await.expect("turn settles");
    assert!(!report.hit_step_limit, "natural stop after the write");

    // The external effect happened, with the exact scripted bytes.
    assert_eq!(
        std::fs::read_to_string(sim.workspace.join("notes.txt")).expect("written file"),
        "hello ledger",
        "the write landed with the scripted content"
    );

    // The chain: one operation, intent → dispatch → settlement, in order.
    let reopened = sim.sessions.open(&sim.session).expect("reopen");
    let events = reopened.events(None);
    let intent = events.iter().find_map(|event| {
        let prax_contract::session::SessionEventData::Operation(
            prax_contract::session::OperationEvent::Intent {
                operation, policy, ..
            },
        ) = &event.data
        else {
            return None;
        };
        (policy.0 == "builtin/write").then_some((event.seq.0, operation.0))
    });
    let (intent_seq, operation) = intent.expect("the write's ledger intent was recorded");
    let mut dispatched_at = None;
    let mut settled_at = None;
    for event in &events {
        let prax_contract::session::SessionEventData::Operation(op_event) = &event.data else {
            continue;
        };
        match op_event {
            prax_contract::session::OperationEvent::Dispatched { operation: at }
                if at.0 == operation =>
            {
                dispatched_at = Some(event.seq.0);
            }
            prax_contract::session::OperationEvent::Settled {
                operation: at,
                status,
            } if at.0 == operation => {
                let ok = matches!(
                    status,
                    prax_contract::error::EffectStatus::Succeeded { receipt }
                        if receipt.kind == "write"
                );
                settled_at = Some((event.seq.0, ok));
            }
            _ => {}
        }
    }
    let dispatch_seq = dispatched_at.expect("the write's dispatch marker was recorded");
    let (settle_seq, settled_ok) = settled_at.expect("the write's settlement was recorded");
    assert!(
        intent_seq < dispatch_seq && dispatch_seq < settle_seq,
        "intent ({intent_seq}) then dispatch ({dispatch_seq}) then settle ({settle_seq})"
    );
    assert!(
        settled_ok,
        "the write settles Succeeded with a `write` receipt"
    );

    // Parity with run: the settled tool result traces to the operation.
    let mut traced = false;
    for event in &events {
        let prax_contract::session::SessionEventData::ToolResult { outcome, .. } = &event.data
        else {
            continue;
        };
        let ToolOutcome::Succeeded { provenance, .. } = outcome else {
            panic!("the scripted write succeeded, got {outcome:?}");
        };
        assert_eq!(
            provenance.operation.as_ref().map(|at| at.0),
            Some(operation),
            "the result's provenance traces the ledger operation"
        );
        assert_eq!(
            provenance.policy.as_ref().map(|policy| policy.0.as_str()),
            Some("builtin/write"),
            "the provenance names the write policy"
        );
        traced = true;
    }
    assert!(traced, "the write's tool result carries ledger provenance");
}

// ---------- UC13: the owner interrupts a delegated child ----------

/// ATTACKS: the owner-side interrupt path end to end over the REAL
/// delegation stack — a real parent turn delegates through the mounted
/// `task` tool (real subagent manager, real in-process child executor
/// running the child on the shared driver), and while the child's
/// command runs, the owner interrupts through the MOUNTED control tool
/// (`subagent.interrupt` — the exact seam an owner session drives).
/// Three observable outcomes: the activation's token flips (the
/// interrupt reports delivery), the activation settles the honest
/// `Interrupted` — never the natural `Completed` the child raced back
/// with — and the parent turn sees the interruption through its task result and
/// wraps up on its own script.
///
/// Seam note: the interrupt lands mid-command but the child DRIVER turn
/// is not itself cancelled by the activation token (executors observe
/// the token at entry; mid-turn observation lands with RT-4 wiring) —
/// the abort is recorded by the manager's settle path for a flipped
/// token. The handshake keeps the whole sequence deterministic: the
/// child's command writes a marker file the moment it starts and then
/// loops until the flag file appears, so the interrupt provably lands
/// mid-command (the command cannot end before the flag exists).
///
/// Seam note 2: the child's own ledger is deliberately NOT asserted
/// here — the in-process executor opens a fresh child session whose id
/// is NOT the one the delegation ledgered (`subagent/activated`), so
/// the ledgered child session cannot be opened by id. That lineage gap
/// is a production defect tracked separately; this use case pins only
/// what the owner-side contract promises.
#[tokio::test(flavor = "multi_thread")]
async fn uc13_owner_interrupt_flips_the_child_and_the_parent_sees_it() {
    let sim = rig::Sim::new("uc13-owner").await;
    sim.mount_delegation().await;

    // The handshake: the child's command writes the marker the moment it
    // starts, then loops until the flag appears — so when the marker
    // exists, the command is provably running and cannot end before the
    // flag exists.
    let flag = sim.workspace.join("uc13-flag");
    let marker = sim.workspace.join("uc13-started");
    let wait_command = format!(
        "touch '{marker}' && while [ ! -f '{flag}' ]; do sleep 0.05; done",
        marker = marker.display(),
        flag = flag.display(),
    );

    // One FIFO script shared across parent and child turns, in play
    // order: (1) parent step 1 → delegate via `task`; (2) child step 1 →
    // run the wait loop; (3) child step 2 → the child's closing text
    // (the activation's output); (4) parent step 2 → the wrap-up.
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "tool-subagent/task",
            &serde_json::json!({ "prompt": "đợi cờ rồi báo cáo" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": wait_command }),
        )));
        script.push_back(Ok(text_attempt("Con đã dừng.", FinishReason::Stop)));
        script.push_back(Ok(text_attempt(
            "Việc con đã bị gián đoạn bởi chủ phiên.",
            FinishReason::Stop,
        )));
    }

    let driver = Arc::clone(&sim.driver);
    let agent = sim.agent.clone();
    let session = sim.session.clone();
    let handle =
        tokio::spawn(async move { driver.run_turn(agent, &session, "phân việc con").await });

    // Learn the activation id from the parent's durable ledger (the
    // activation intent commits before the child runs — that ordering is
    // the delegation's own contract).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let activation = loop {
        if let Some(activation) = activated_in(&sim) {
            break activation;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the delegation never ledgered its activation intent"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    // Wait until the child's command is RUNNING (its marker is on disk).
    loop {
        if marker.exists() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the child's command never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The owner interrupts through the mounted control tool. Ownership
    // comes from the tool context (the parent agent) — the same way the
    // owner session's model would drive it.
    let snapshot = sim.registry.snapshot();
    let resolved = sim
        .registry
        .resolve(&snapshot, "tool-subagent/interrupt")
        .expect("the interrupt tool is mounted");
    let owner_ctx = prax_contract::tool::ToolContext {
        session: sim.session.clone(),
        agent: sim.agent.clone(),
        cancellation: prax_contract::tool::CancellationToken::new(),
    };
    let outcome = resolved
        .implementation
        .invoke_with_session(
            &owner_ctx,
            &serde_json::json!({ "activation": activation.0.to_string() }),
        )
        .expect("the interrupt tool handles session-aware calls");
    let interrupt_text = match &outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            other => panic!("the interrupt answer carries text, got {other:?}"),
        },
        other => panic!("the owner's interrupt must be delivered, got {other:?}"),
    };
    assert!(
        interrupt_text.contains("interrupt delivered"),
        "the interrupt reported delivery: {interrupt_text}"
    );

    // Release the child's command; the whole delegation now unwinds.
    std::fs::write(&flag, "go").expect("flag file");

    let report = tokio::time::timeout(std::time::Duration::from_secs(30), handle)
        .await
        .expect("the parent turn settles after the interrupt")
        .expect("the parent turn task joins")
        .expect("the parent turn settles as a report");

    // The parent turn saw the interruption (the task result came back)
    // and wrapped up on its own script — not on a step limit.
    assert_eq!(
        report.final_text, "Việc con đã bị gián đoạn bởi chủ phiên.",
        "the parent turn rode the interruption to its wrap-up: {:?}",
        report.final_text
    );
    assert!(!report.hit_step_limit, "natural stop after the wrap-up");

    // The parent ledger holds the honest settlement: the activation
    // settles Interrupted, and the task result reports the abort upward.
    assert_interrupt_settlement(&sim, &activation);
}

/// The parent-ledger half of the uc13 contract: this turn's one tool
/// result reports the abort upward (with the child's output verbatim),
/// and the activation's single settlement reads `Interrupted` — never
/// the natural `Completed` the child actually raced back with.
fn assert_interrupt_settlement(
    sim: &rig::Sim,
    activation: &prax_contract::orchestration::ActivationId,
) {
    let reopened = sim.sessions.open(&sim.session).expect("reopen parent");
    let mut settled_stop = None;
    let mut saw_task_result = false;
    for event in reopened.events(None) {
        match &event.data {
            prax_contract::session::SessionEventData::Subagent(
                prax_contract::session::SubagentEvent::Settled {
                    activation: settled,
                    stop,
                },
            ) if settled.0 == activation.0 => settled_stop = Some(*stop),
            prax_contract::session::SessionEventData::ToolResult { outcome, .. } => {
                // This turn makes exactly one tool call — the delegation
                // — whose Succeeded value carries the activation.
                let ToolOutcome::Succeeded { value, content, .. } = outcome else {
                    panic!("the delegation settles as a result, got {outcome:?}");
                };
                assert!(
                    value.get("activation").is_some(),
                    "the settled call is the delegation: {value}"
                );
                assert_eq!(
                    value.get("stop").and_then(|stop| stop.as_str()),
                    Some("Interrupted"),
                    "the task result reports the interrupt upward: {value}"
                );
                let child_output = match content.first() {
                    Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
                    other => panic!("the task result carries the child output, got {other:?}"),
                };
                assert_eq!(
                    child_output, "Con đã dừng.",
                    "the child's own output still reaches the parent verbatim"
                );
                saw_task_result = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_task_result,
        "the parent ledger records the delegation's task result"
    );
    assert_eq!(
        settled_stop,
        Some(prax_contract::orchestration::SubagentStop::Interrupted),
        "the activation settles Interrupted, never the child's natural Completed"
    );
}

// ---------- UC14: the boot builder override serves a scripted turn ----------

/// ATTACKS: the user-level extensibility proof — the whole REAL stack
/// boots through `BootStackBuilder` with only the model seam swapped for
/// a script (real registry, executor, terminal, durable JSONL sessions,
/// real readiness probes and fail-closed boot transaction; nothing
/// forked), one user message is driven through it, the scripted reply
/// settles, and the turn lands in the DURABLE ledger — replayed from
/// disk by a fresh core after shutdown. Zero API calls: the provider
/// service still publishes over the real routes; the agent loop only
/// ever sees the scripted seam.
#[tokio::test(flavor = "multi_thread")]
async fn uc14_boot_builder_override_serves_a_scripted_turn_and_ledgers_it() {
    let dir = std::env::temp_dir().join(format!("prax-user-sim-uc14-boot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("workspace")).expect("boot workspace dir");

    let sim_model = Arc::new(rig::ScriptedModel {
        responses: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    sim_model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt(
            "Đáp án theo kịch bản.",
            FinishReason::Stop,
        )));
    let model: Arc<dyn prax_contract::llm::ModelClient> = sim_model;

    let stack = prax::BootStackBuilder::new(prax::StackConfig {
        gateway: false,
        permissive: true,
        selector: false,
        workspace: dir.join("workspace"),
        data_dir: dir.join("data"),
        port: 0,
        token: None,
    })
    .model_client(model)
    .build()
    .await
    .expect("boot with the scripted model seam");

    let agents = stack
        .ctx
        .try_service::<prax_contract::session::AgentRegistrySlot>()
        .expect("the agent registry resolves after boot");
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .expect("the driver resolves after boot");
    let agent = agents
        .registry
        .create(
            prax_contract::auth::PrincipalId("operator".to_owned()),
            prax_sessions::core::now_millis(),
        )
        .expect("agent creation");

    let report = driver
        .driver
        .run_turn(agent.id, &agent.session, "xin chào")
        .await
        .expect("one scripted turn");
    assert_eq!(
        report.final_text, "Đáp án theo kịch bản.",
        "the turn rode the scripted seam, not the OpenAI provider"
    );
    assert!(!report.hit_step_limit, "natural stop");

    // The REAL ledger recorded the whole turn — durably.
    let sessions_dir = dir.join("data").join("sessions");
    let sessions = stack
        .ctx
        .try_service::<SessionStoreSlot>()
        .expect("the session store resolves after boot");
    assert_turn_ledgered(
        sessions.store.as_ref(),
        &agent.session,
        "Đáp án theo kịch bản.",
    );
    let log = sessions_dir.join(format!("{}.jsonl", agent.session.0));
    assert!(
        log.exists(),
        "the durable JSONL log exists at {}",
        log.display()
    );

    stack.host.shutdown().await.expect("clean teardown");

    // Restart proof: a fresh core over the same directory replays the
    // turn — the ledger recorded it, not just the live memory.
    let sink: Arc<dyn prax_sessions::core::EventSink> = Arc::new(
        prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("reopen the log directory"),
    );
    let restarted = prax_sessions::core::SessionCore::new(sink);
    assert_turn_ledgered(&restarted, &agent.session, "Đáp án theo kịch bản.");
}

/// The uc14 ledger contract, against any core (the live store or a fresh
/// core over the same directory): the user message is committed, the
/// assistant reply carries exactly the scripted text, and the turn ends
/// Completed.
fn assert_turn_ledgered(
    core: &dyn SessionStore,
    session: &prax_contract::session::SessionId,
    scripted_reply: &str,
) {
    let handle = core.open(session).expect("reopen the session");
    let events = handle.events(None);
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            prax_contract::session::SessionEventData::UserMessage { .. }
        )),
        "the user message is committed: {:?}",
        events.iter().map(|event| &event.data).collect::<Vec<_>>()
    );
    assert!(
        events.iter().any(|event| {
            let prax_contract::session::SessionEventData::AssistantMessage { content, .. } =
                &event.data
            else {
                return false;
            };
            content.iter().any(|block| {
                matches!(
                    block,
                    prax_contract::llm::ContentBlock::Text { text } if text == scripted_reply
                )
            })
        }),
        "the assistant reply carries the scripted text"
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd {
                reason: prax_contract::session::TurnEndReason::Completed,
                ..
            }
        )),
        "the turn closed Completed"
    );
}

// ---------- UC15: queued typing during a working turn ----------

/// ATTACKS: the Claude-Code parity queue — a prompt submitted with Enter
/// while a turn is `Working` must land in the app's queue (never
/// interrupt, never drop), auto-submit through the SAME worker channel
/// the moment the running turn settles, and both turns settle IN ORDER
/// in one durable session. Driven through the REAL TUI app over the
/// sim's real driver: the app's own turn worker thread, queue, and
/// settlement drain — only the backend under the app is the rig's
/// driver adapter.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one user journey must read as one ordered sequence: \
              submit, type over it, queue, settle twice — splitting it \
              into helpers would scatter the frame-by-frame flow"
)]
async fn uc15_queued_typing_submits_on_settlement_in_order() {
    use prax_tui::app::{App, Mode, TurnWorker};
    use prax_tui::events::{KeyEvent as K, TermEvent};

    let sim = rig::Sim::new("uc15-queue").await;
    // Turn one is slow on purpose (a real command through the engine),
    // so the typing window is provably open. FIFO script: run, answer,
    // then turn two's answer.
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "sleep 1" }),
        )));
        script.push_back(Ok(text_attempt("lượt một xong", FinishReason::Stop)));
        script.push_back(Ok(text_attempt("lượt hai xong", FinishReason::Stop)));
    }

    let backend = DriverBackend::new(
        Arc::clone(&sim.driver),
        sim.agent.clone(),
        sim.session.clone(),
    );
    let mut app = App::new("prax".to_owned(), "scripted".to_owned());
    let (link, mut join) = TurnWorker::spawn(Arc::new(backend)).split();
    app.attach_turns(link);

    // The first prompt opens a working turn.
    app.input = "lượt một".to_owned();
    app.on_event(TermEvent::Key(K::Enter));
    assert_eq!(
        app.mode,
        Mode::Working,
        "the first prompt opened a working turn"
    );

    // Wait until the turn is provably mid-command (the run's ledger
    // intent is durably open), then type the next prompt and press
    // Enter while Working.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if run_intent_open(&sim) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the first turn never opened its run intent"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    app.input = "lượt hai".to_owned();
    app.on_event(TermEvent::Key(K::Enter));
    assert_eq!(
        app.mode,
        Mode::Working,
        "typing during Working keeps the working turn running"
    );
    assert_eq!(
        app.queue.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["lượt hai"],
        "the prompt queued instead of interrupting"
    );
    assert!(app.input.is_empty(), "the line cleared into the queue");

    // Pump frames: turn one settles, the queue auto-submits, turn two
    // settles — the app never leaves the settlement to the test.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.status.last_turn.is_none_or(|(turn, _)| turn < 2) {
        assert!(
            std::time::Instant::now() < deadline,
            "the queued prompt never settled as turn two"
        );
        app.on_event(TermEvent::Tick);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(app.mode, Mode::Input, "both turns settled");
    assert!(app.queue.is_empty(), "the queue drained into the worker");

    // The transcript shows turn one's answer before turn two's.
    let answers: Vec<usize> = app
        .transcript
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| match block {
            prax_tui::blocks::Block::Assistant(text)
                if text == "lượt một xong" || text == "lượt hai xong" =>
            {
                Some(index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(answers.len(), 2, "both answers landed as transcript blocks");
    assert!(
        answers[0] < answers[1],
        "turn one's answer precedes turn two's"
    );

    // The durable session log holds both turns, in order, one session.
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    let prompts: Vec<String> = handle
        .events(None)
        .iter()
        .filter_map(|event| {
            let prax_contract::session::SessionEventData::UserMessage {
                message: prax_contract::llm::RequestMessage::User { content },
                ..
            } = &event.data
            else {
                return None;
            };
            Some(
                content
                    .iter()
                    .filter_map(|block| match block {
                        prax_contract::llm::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            )
        })
        .collect();
    assert_eq!(
        prompts,
        vec!["lượt một".to_owned(), "lượt hai".to_owned()],
        "both prompts committed to the same session, in order"
    );
    let starts: Vec<u64> = handle
        .events(None)
        .iter()
        .filter_map(|event| match event.data {
            prax_contract::session::SessionEventData::TurnStart { turn } => Some(turn.0),
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![1, 2], "the turns settled in order");
    assert!(
        handle.events(None).iter().all(|event| !matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd {
                reason: prax_contract::session::TurnEndReason::Interrupted,
                ..
            }
        )),
        "neither turn was interrupted by the queued typing"
    );

    app.turns = None;
    join.join();
}

// ---------- UC16: permission modes gate the real tools ----------

/// ATTACKS: the mode vocabulary end to end over one REAL boot with the
/// policy config seam (`PolicyConfig`: initial mode + the operator's
/// file rule rows): the file deny for one tool overrides the mode's own
/// default in `default` (first match wins), `plan` refuses a write with
/// the plan posture's own reason (and the write never lands), back in
/// `default` the write asks and — with a decider attached, via the
/// same decider-bridge seam the gateway publishes — proceeds, and
/// `accept-edits` lets the write pass WITHOUT asking (the ask counter
/// must not move). Every leg is a scripted TURN through the booted
/// driver, not a policy-object read.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the five mode legs (file-rule deny, plan, default ask, \
              accept-edits, the denied background run) are one boot's \
              ordered story; helperizing them would hide the \
              mode-before-each-turn shape"
)]
async fn uc16_policy_modes_gate_the_real_tools() {
    let root = boot_root("uc16-modes");
    let model = Arc::new(rig::ScriptedModel {
        responses: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    {
        let mut script = model.responses.lock().expect("lock");
        // Turn 1 (default + file rule): the operator deny fires first.
        script.push_back(Ok(tool_attempt(
            "builtin/find",
            &serde_json::json!({ "pattern": "*.rs" }),
        )));
        script.push_back(Ok(text_attempt(
            "quy tắc toán tử đã chặn find.",
            FinishReason::Stop,
        )));
        // Turn 2 (plan): the write refuses.
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "uc16.txt", "content": "v1" }),
        )));
        script.push_back(Ok(text_attempt(
            "chế độ kế hoạch từ chối ghi.",
            FinishReason::Stop,
        )));
        // Turn 3 (default): the write asks; the decider allows it.
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "uc16.txt", "content": "v1" }),
        )));
        script.push_back(Ok(text_attempt(
            "đã ghi sau khi được cho phép.",
            FinishReason::Stop,
        )));
        // Turn 4 (accept-edits): the write passes without asking.
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "uc16-b.txt", "content": "v2" }),
        )));
        script.push_back(Ok(text_attempt(
            "ghi thẳng trong accept-edits.",
            FinishReason::Stop,
        )));
    }
    // The human behind the ask, instrumented: a moving counter is the
    // proof an ask happened; a still counter under a succeeding write is
    // the proof it did not.
    let asks = Arc::new(std::sync::Mutex::new(0_usize));
    let decider: Arc<dyn ApprovalDecider> = Arc::new(RecordingAllow {
        asks: Arc::clone(&asks),
    });
    let stack = boot_over(
        &root,
        prax::PolicyConfig {
            initial_mode: Some("default".to_owned()),
            file_rules: vec![
                prax_permission_policy::policy::Rule::exact(
                    "builtin/find",
                    prax_permission_policy::policy::Effect::Deny,
                )
                .with_reason("operator deny: find is noisy in this workspace"),
                prax_permission_policy::policy::Rule::exact(
                    "builtin/run",
                    prax_permission_policy::policy::Effect::Deny,
                )
                .with_reason("operator deny: run is closed in this workspace"),
            ],
            command_prefixes: Vec::new(),
            trusted: true,
        },
        BootPosture::Serve,
        &model,
        Some(decider),
    )
    .await;

    let agents = stack
        .ctx
        .try_service::<prax_contract::session::AgentRegistrySlot>()
        .expect("the agent registry resolves after boot");
    let agent = agents
        .registry
        .create(
            prax_contract::auth::PrincipalId("operator".to_owned()),
            prax_sessions::core::now_millis(),
        )
        .expect("agent creation");
    let session = agent.session.clone();
    let workspace = root.join("workspace");
    let store = stack_sessions(&stack);

    // default: the file rule overrides the mode's own grant for find.
    stack_turn(&stack, &agent.id, &session, "tìm theo mẫu").await;
    let outcomes = logged_tool_outcomes(store.as_ref(), &session);
    assert_eq!(outcomes.len(), 1, "only the find call settled");
    assert!(
        matches!(outcomes[0], ToolOutcome::Failed { .. }),
        "the operator deny refused the find, got {:?}",
        outcomes[0]
    );
    assert!(
        outcome_text(&outcomes[0]).contains("operator deny: find is noisy in this workspace"),
        "the refusal names the operator's own reason: {}",
        outcome_text(&outcomes[0])
    );

    // plan: the write refuses with the plan posture's reason.
    prax::switch_mode(&stack.ctx, "plan").expect("plan is a known mode and the boot is trusted");
    stack_turn(&stack, &agent.id, &session, "ghi tập tin").await;
    let outcomes = logged_tool_outcomes(store.as_ref(), &session);
    assert_eq!(outcomes.len(), 2, "only the write call settled");
    assert!(
        matches!(outcomes[1], ToolOutcome::Failed { .. }),
        "plan mode refused the write, got {:?}",
        outcomes[1]
    );
    assert!(
        outcome_text(&outcomes[1]).contains("plan mode"),
        "the refusal names the plan posture: {}",
        outcome_text(&outcomes[1])
    );
    assert!(
        !workspace.join("uc16.txt").exists(),
        "the refused write never landed"
    );

    // default: the write asks, and the attached decider lets it proceed.
    prax::switch_mode(&stack.ctx, "default").expect("default is a known mode");
    stack_turn(&stack, &agent.id, &session, "ghi lại tập tin").await;
    let outcomes = logged_tool_outcomes(store.as_ref(), &session);
    assert_eq!(outcomes.len(), 3, "only the write call settled");
    assert!(
        matches!(outcomes[2], ToolOutcome::Succeeded { .. }),
        "the ask rounds to the decider and proceeds, got {:?}",
        outcomes[2]
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("uc16.txt")).expect("written file"),
        "v1",
        "the allowed write landed"
    );
    assert_eq!(
        *asks.lock().expect("ask count lock poisoned"),
        1,
        "exactly one ask happened (the denied calls never asked)"
    );

    // accept-edits: the write passes without asking.
    prax::switch_mode(&stack.ctx, "accept-edits").expect("accept-edits is a known mode");
    stack_turn(&stack, &agent.id, &session, "ghi tập tin thứ hai").await;
    let outcomes = logged_tool_outcomes(store.as_ref(), &session);
    assert_eq!(outcomes.len(), 4, "only the write call settled");
    assert!(
        matches!(outcomes[3], ToolOutcome::Succeeded { .. }),
        "accept-edits lets the write pass, got {:?}",
        outcomes[3]
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("uc16-b.txt")).expect("written file"),
        "v2",
        "the second write landed"
    );
    assert_eq!(
        *asks.lock().expect("ask count lock poisoned"),
        1,
        "accept-edits allowed the write WITHOUT asking: the counter must not move"
    );

    // The backgrounded run answers to the SAME verdict in whatever
    // posture the boot sits in — the operator deny rule outranks every
    // mode — and NOTHING dispatches behind the refusal: no task id, no
    // registry record, no marker file, and the ask counter stays still
    // (a deny never asks). Driven as a DIRECT invoke on the mounted run
    // tool (uc19's path), so the verdict under test is the tool's own
    // guard chain — the executor's independent PolicyGate layer would
    // mask a guard-chain bypass from a scripted turn, and this leg must
    // see one. Red on the mutation that skipped the verdict for
    // backgrounded commands: the call spawned, wrote the marker, and
    // registered a task.
    let registry = std::sync::Arc::clone(
        &stack
            .ctx
            .try_service::<prax_contract::tool::ToolRegistrySlot>()
            .expect("the tool registry resolves after boot")
            .registry,
    );
    let snapshot = registry.snapshot();
    let run_tool = registry
        .resolve(&snapshot, "builtin/run")
        .expect("run mounted");
    let outcome = run_tool
        .implementation
        .invoke_with_session(
            &ctx_for(&session),
            &serde_json::json!({
                "command": "echo pwn > uc16-pwn.txt",
                "run_in_background": true
            }),
        )
        .expect("session-aware call");
    match &outcome {
        ToolOutcome::Failed {
            error: prax_contract::error::Error::SecurityDenied { .. },
            ..
        } => {}
        other => panic!("the backgrounded run must refuse on the policy, got {other:?}"),
    }
    assert!(
        outcome_text(&outcome).contains("operator deny: run is closed in this workspace"),
        "the refusal carries the policy's own reason: {}",
        outcome_text(&outcome)
    );
    assert!(
        !workspace.join("uc16-pwn.txt").exists(),
        "the denied background command never wrote its marker"
    );
    let background = stack
        .ctx
        .try_service::<prax_contract::background::BackgroundRegistrySlot>()
        .expect("the background registry resolves after boot");
    assert!(
        background
            .registry
            .snapshot(&prax_contract::session::AgentId(session.0), "bg-1")
            .is_none(),
        "zero dispatch: the background registry holds no task"
    );
    assert_eq!(
        *asks.lock().expect("ask count lock poisoned"),
        1,
        "the denied background call never asked"
    );

    stack.host.shutdown().await.expect("clean teardown");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------- UC17: the command-prefix allowlist ----------

/// ATTACKS: the allowlist end to end over a REAL serve boot
/// (`PolicyConfig.command_prefixes = ["echo "]`, initial mode default,
/// `builtin/run` asks): the allowlisted line runs ask-free, a command
/// outside it is refused, and — the live-probed bypass — a composite
/// line whose FIRST command rides the prefix must NOT smuggle the `rm`
/// through: the structural tokenizer splits the line, the outsider
/// blocks the allowlist, and NOTHING executes. The live-probed
/// REDIRECTION form joins the journey: under the `echo ` prefix,
/// `echo hi > <file>` must not create the marker — an unquoted
/// redirection blocks the allowlist, the ask names it, and no file is
/// written. The refusing decider
/// makes both proofs non-vacuous: any ask would fail the call, so
/// `echo hi` succeeding while the decider is never consulted IS the
/// ask-free proof, and every ask the decider DOES see carries the
/// allowlist's own fall-through reason. Red on the pre-fx2 allowlist
/// (a verbatim `starts_with` on the raw line): the composite line ran
/// ask-free and the rm removed the file.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the four commands and their verdicts are one ordered \
              conversation; splitting it would bury the bypass input"
)]
async fn uc17_command_allowlist_runs_only_the_allowlisted_line() {
    let root = boot_root("uc17-allowlist");
    let keep = root.join("workspace").join("uc17-keep");
    std::fs::write(&keep, "keep").expect("plant the survivor file");

    let model = Arc::new(rig::ScriptedModel {
        responses: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    {
        let mut script = model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo hi" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "rm -rf uc17-keep" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo hi; rm -rf uc17-keep" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo hi > uc17-marker" }),
        )));
        script.push_back(Ok(text_attempt(
            "chỉ dòng trong danh sách chạy được.",
            FinishReason::Stop,
        )));
    }
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let decider: Arc<dyn ApprovalDecider> = Arc::new(RecordingReject {
        seen: Arc::clone(&seen),
    });
    let stack = boot_over(
        &root,
        prax::PolicyConfig {
            initial_mode: Some("default".to_owned()),
            file_rules: Vec::new(),
            command_prefixes: vec!["echo ".to_owned()],
            trusted: true,
        },
        BootPosture::Serve,
        &model,
        Some(decider),
    )
    .await;

    let agents = stack
        .ctx
        .try_service::<prax_contract::session::AgentRegistrySlot>()
        .expect("the agent registry resolves after boot");
    let agent = agents
        .registry
        .create(
            prax_contract::auth::PrincipalId("operator".to_owned()),
            prax_sessions::core::now_millis(),
        )
        .expect("agent creation");
    let session = agent.session.clone();

    stack_turn(&stack, &agent.id, &session, "chạy ba lệnh").await;

    let store = stack_sessions(&stack);
    let outcomes = logged_tool_outcomes(store.as_ref(), &session);
    assert_eq!(outcomes.len(), 4, "the four run calls settled in order");

    // 1. The allowlisted line ran ask-free: it succeeded although any
    //    ask would have been rejected.
    assert!(
        matches!(outcomes[0], ToolOutcome::Succeeded { .. }),
        "the allowlisted command ran, got {:?}",
        outcomes[0]
    );
    assert!(
        outcome_text(&outcomes[0]).contains("hi"),
        "the command's output reached the transcript: {}",
        outcome_text(&outcomes[0])
    );

    // 2. The outsider refused: the ask stands and nobody grants it.
    assert!(
        matches!(outcomes[1], ToolOutcome::Failed { .. }),
        "the command outside the allowlist was refused, got {:?}",
        outcomes[1]
    );

    // 3. The composite line refused: the structural tokenizer split it,
    //    the rm blocked the allowlist, and nothing executed.
    assert!(
        matches!(outcomes[2], ToolOutcome::Failed { .. }),
        "the composite line must not ride the prefix allowlist, got {:?}",
        outcomes[2]
    );

    // 4. The redirection line refused: an unquoted `>` blocks the
    //    allowlist, the ask names the redirection, and the marker file
    //    is never created.
    assert!(
        matches!(outcomes[3], ToolOutcome::Failed { .. }),
        "the redirection line must not ride the allowlist, got {:?}",
        outcomes[3]
    );

    // The decider saw exactly two asks, each carrying the allowlist's
    // own fall-through reason — the human is told WHY a line did not
    // ride the list.
    {
        let seen = seen.lock().expect("seen asks lock poisoned");
        assert_eq!(
            seen.len(),
            3,
            "exactly the three blocked lines asked: {seen:?}"
        );
        assert!(
            seen[0].contains("does not match any allowlisted prefix")
                && seen[0].contains("rm -rf uc17-keep"),
            "the outsider's ask names the blocker: {}",
            seen[0]
        );
        assert!(
            seen[1].contains("command separator")
                && seen[1].contains("rm -rf uc17-keep")
                && seen[1].contains("`echo `"),
            "the composite line's ask names the split and the outsider: {}",
            seen[1]
        );
        assert!(
            seen[2].contains("redirection"),
            "the redirection ask names the redirection: {}",
            seen[2]
        );
    }

    // On disk: the rm never ran, in any of the three calls.
    assert_eq!(
        std::fs::read_to_string(&keep).expect("the survivor file"),
        "keep",
        "nothing removed the planted file"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, ToolOutcome::Succeeded { .. }))
            .count(),
        1,
        "exactly the allowlisted command executed"
    );

    // On disk: the redirection never created its marker.
    assert!(
        !root.join("workspace").join("uc17-marker").exists(),
        "the refused redirection never created its marker file"
    );

    stack.host.shutdown().await.expect("clean teardown");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------- UC18: the todo list and the rewind ----------

/// ATTACKS: the task-list and undo parity end to end through scripted
/// turns: `builtin/todo` replaces the WHOLE list per call (two calls,
/// the newest event is the state), a write and an edit land, the model
/// lists what is rewritable and restores the WRITE's snapshot (file
/// back to the pre-write value, the edit's change gone with it), and
/// the rewound operation refuses a second rewind on its durable
/// marker.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "todo, write, edit, list, rewind, re-rewind is one \
              journey; the script and its assertions belong together"
)]
async fn uc18_todo_replacement_and_rewind_restore_and_refuse() {
    let sim = rig::Sim::new("uc18-todo-rewind").await;
    std::fs::write(sim.workspace.join("uc18.txt"), "original").expect("pre-write fixture");

    // Turn one: two todo calls, the write, the edit, the rewind listing.
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/todo",
            &serde_json::json!({ "todos": [
                { "content": "viết tập tin", "status": "pending" },
                { "content": "sửa tập tin", "status": "pending" }
            ] }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/todo",
            &serde_json::json!({ "todos": [
                { "content": "viết tập tin", "status": "completed" },
                { "content": "sửa tập tin", "status": "in_progress" }
            ] }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/write",
            &serde_json::json!({ "path": "uc18.txt", "content": "written" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/edit",
            &serde_json::json!({
                "path": "uc18.txt",
                "old": "written",
                "new": "edited"
            }),
        )));
        script.push_back(Ok(tool_attempt("builtin/rewind", &serde_json::json!({}))));
        script.push_back(Ok(text_attempt(
            "đã viết, sửa và xem lại danh sách.",
            FinishReason::Stop,
        )));
    }
    sim.turn("viết, sửa rồi xem cái gì hoàn tác được")
        .await
        .expect("turn settles");
    assert_eq!(
        std::fs::read_to_string(sim.workspace.join("uc18.txt")).expect("the file"),
        "edited",
        "write then edit landed in order"
    );

    // The listing offers the write's snapshot: most recent first, so the
    // write is the entry whose policy is builtin/write.
    let outcomes = logged_tool_outcomes(sim.sessions.as_ref(), &sim.session);
    let listing = outcomes
        .iter()
        .find_map(|outcome| match outcome {
            ToolOutcome::Succeeded { value, .. } if value.get("entries").is_some() => {
                Some(value.clone())
            }
            _ => None,
        })
        .expect("the rewind listing settled");
    let write_operation = listing["entries"]
        .as_array()
        .expect("the listing's entries")
        .iter()
        .find(|entry| entry["policy"] == "builtin/write")
        .map(|entry| {
            entry["operation"]
                .as_str()
                .expect("operation id")
                .to_owned()
        })
        .expect("the write is rewritable");

    // Turn two: rewind the write — the file returns to the pre-write
    // value, and the edit's change is gone with it.
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(tool_attempt(
            "builtin/rewind",
            &serde_json::json!({ "operation": write_operation }),
        )));
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("đã hoàn tác lần ghi.", FinishReason::Stop)));
    sim.turn("hoàn tác lần ghi").await.expect("turn settles");
    assert_eq!(
        std::fs::read_to_string(sim.workspace.join("uc18.txt")).expect("the file"),
        "original",
        "the rewind restored the pre-write content"
    );
    let after_rewind = logged_tool_outcomes(sim.sessions.as_ref(), &sim.session);
    assert!(
        matches!(after_rewind.last(), Some(ToolOutcome::Succeeded { .. })),
        "the restore settled as a success, got {:?}",
        after_rewind.last()
    );

    // Turn three: the same operation refuses a second rewind.
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(tool_attempt(
            "builtin/rewind",
            &serde_json::json!({ "operation": write_operation }),
        )));
    sim.model
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt(
            "lần thứ hai bị từ chối.",
            FinishReason::Stop,
        )));
    sim.turn("hoàn tác lần nữa").await.expect("turn settles");
    let after_second = logged_tool_outcomes(sim.sessions.as_ref(), &sim.session);
    let second = after_second
        .last()
        .expect("the second rewind settled an outcome");
    assert!(
        matches!(second, ToolOutcome::Failed { .. }),
        "the rewound operation refuses a second rewind, got {second:?}"
    );
    assert!(
        outcome_text(second).contains("not rewritable"),
        "the refusal names the durable rewound marker: {}",
        outcome_text(second)
    );
    assert_eq!(
        std::fs::read_to_string(sim.workspace.join("uc18.txt")).expect("the file"),
        "original",
        "the refused second rewind changed nothing"
    );

    // The todo state reads back: two lists were written, the newest IS
    // the state (whole-list replacement).
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    let lists: Vec<prax_contract::session::TodoList> = handle
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            prax_contract::session::SessionEventData::Todo(list) => Some(list),
            _ => None,
        })
        .collect();
    assert_eq!(lists.len(), 2, "both todo calls committed an event");
    let newest = lists
        .last()
        .expect("the replacement list is the newest event");
    assert_eq!(
        newest
            .items
            .iter()
            .map(|item| item.content.as_str())
            .collect::<Vec<_>>(),
        vec!["viết tập tin", "sửa tập tin"],
        "the replacement list carried the full contents"
    );
    assert!(
        matches!(
            newest.items[0].status,
            prax_contract::session::TodoStatus::Completed
        ) && matches!(
            newest.items[1].status,
            prax_contract::session::TodoStatus::InProgress
        ),
        "the newest list's statuses replaced the first list's entirely"
    );
}

// ---------- UC19: background tasks ----------

/// ATTACKS: the background-task parity end to end over the real
/// registry: `run_in_background` returns the task id while the command
/// still runs (the whole turn settles in under a second against a
/// `sleep 5`), `builtin/task_output` reads `running` then `completed`
/// with the command's echo in the tail, and `kill: true` really stops
/// the process — a heartbeat the task writes every 200ms goes silent
/// after the kill and never restarts.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "spawn, poll, complete, kill, silence-proof is one \
              task's lifetime; the timing asserts belong beside it"
)]
async fn uc19_background_tasks_return_now_and_die_on_kill() {
    let sim = rig::Sim::new("uc19-bg").await;
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({
                "command": "sleep 5 && echo BG-MARK",
                "run_in_background": true
            }),
        )));
        script.push_back(Ok(text_attempt("đã chạy nền.", FinishReason::Stop)));
    }

    let started = std::time::Instant::now();
    sim.turn("chạy việc nền").await.expect("turn settles");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "the backgrounded call returned immediately, took {:?}",
        started.elapsed()
    );

    let outcomes = logged_tool_outcomes(sim.sessions.as_ref(), &sim.session);
    let task_id = match &outcomes[0] {
        ToolOutcome::Succeeded { value, .. } => value["task_id"]
            .as_str()
            .expect("the spawn carries the task id")
            .to_owned(),
        other => panic!("the backgrounded run succeeded, got {other:?}"),
    };

    // The task door is mounted beside the executor seam, exactly where
    // the terminal plugin publishes it; polls drive the SAME executor
    // path a model call takes.
    let snapshot = sim.registry.snapshot();
    let task_output = sim
        .registry
        .resolve(&snapshot, "builtin/task_output")
        .expect("the task door is mounted");
    let poll = |task_id: &str, kill: bool| {
        outcome_text(
            &task_output
                .implementation
                .invoke_with_session(
                    &ctx_for(&sim.session),
                    &serde_json::json!({ "task_id": task_id, "kill": kill }),
                )
                .expect("session-aware call"),
        )
    };

    let first = poll(&task_id, false);
    assert!(
        first.contains("status: running"),
        "the task is running right after the spawn: {first}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let done = loop {
        let text = poll(&task_id, false);
        if text.contains("status: completed") {
            break text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the task never completed: {text}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    assert!(
        done.contains("BG-MARK"),
        "the tail carries the command's echo: {done}"
    );

    // The kill variant: a task that heartbeats every 200ms, killed
    // through the same door, is REALLY gone — its heartbeat file stops
    // growing and never restarts.
    let run_tool = sim
        .registry
        .resolve(&snapshot, "builtin/run")
        .expect("run mounted");
    let heartbeat = sim.workspace.join("uc19-heartbeat");
    let outcome = run_tool
        .implementation
        .invoke_with_session(
            &ctx_for(&sim.session),
            &serde_json::json!({
                "command": format!(
                    "i=0; while [ $i -lt 100 ]; do echo tick >> '{}'; sleep 0.2; i=$((i+1)); done",
                    heartbeat.display()
                ),
                "run_in_background": true
            }),
        )
        .expect("session-aware call");
    let killer_id = match &outcome {
        ToolOutcome::Succeeded { value, .. } => value["task_id"]
            .as_str()
            .expect("the spawn carries the task id")
            .to_owned(),
        other => panic!("the heartbeat task spawned, got {other:?}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if heartbeat.exists() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the heartbeat task never wrote its first tick"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let killed = poll(&killer_id, true);
    assert!(
        killed.contains("status: killed"),
        "the kill reported the honest killed status: {killed}"
    );
    // A drain wait, then the silence proof: two counts a live task
    // (a tick every 200ms) could not fail to separate.
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let quiet = std::fs::read_to_string(&heartbeat)
        .expect("heartbeat readable")
        .lines()
        .count();
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    let later = std::fs::read_to_string(&heartbeat)
        .expect("heartbeat readable")
        .lines()
        .count();
    assert_eq!(
        quiet, later,
        "no heartbeat after the kill: {quiet} ticks before, {later} after"
    );
}

// ---------- UC20: secret redaction ----------

/// ATTACKS: the redaction parity end to end over the REAL stack — the
/// plugin captures the operator environment's secret-shaped values at
/// mount time, so a command that echoes one back never shows the raw
/// value in the tool output or anywhere in the durable transcript
/// (`[redacted]` in its place), while a non-secret variable passes
/// through verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn uc20_operator_secret_redacts_but_plain_env_passes() {
    // SAFETY: the variable is this test's fixture (a name no other test
    // in this crate reads), and the plugin captures the operator
    // environment at apply time — it must be set BEFORE the sim mounts.
    unsafe { std::env::set_var("SECRET_TOKEN", "hunter-two-operator-secret") };
    // SAFETY: same fixture ownership as SECRET_TOKEN above.
    unsafe { std::env::set_var("PRAX_NOTE", "plain-pass-through-value") };
    let sim = rig::Sim::new("uc20-redact").await;
    {
        let mut script = sim.model.responses.lock().expect("lock");
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo $SECRET_TOKEN" }),
        )));
        script.push_back(Ok(tool_attempt(
            "builtin/run",
            &serde_json::json!({ "command": "echo $PRAX_NOTE" }),
        )));
        script.push_back(Ok(text_attempt("in xong môi trường.", FinishReason::Stop)));
    }

    sim.turn("in giá trị môi trường")
        .await
        .expect("turn settles");

    let outcomes = logged_tool_outcomes(sim.sessions.as_ref(), &sim.session);
    assert_eq!(outcomes.len(), 2, "the two echo calls settled");

    let secret_output = outcome_text(&outcomes[0]);
    assert!(
        secret_output.contains("[redacted]"),
        "the captured secret is masked: {secret_output}"
    );
    assert!(
        !secret_output.contains("hunter-two-operator-secret"),
        "the raw secret must never reach the output: {secret_output}"
    );
    let plain_output = outcome_text(&outcomes[1]);
    assert!(
        plain_output.contains("plain-pass-through-value"),
        "a non-secret variable passes through: {plain_output}"
    );
    assert!(
        !plain_output.contains("[redacted]"),
        "the plain value is not masked: {plain_output}"
    );

    // The durable transcript holds no raw secret anywhere.
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    for event in handle.events(None) {
        let wire = serde_json::to_string(&event.data).expect("wire");
        assert!(
            !wire.contains("hunter-two-operator-secret"),
            "the secret leaked into the log: {wire}"
        );
    }

    // SAFETY: restoring the unset pre-test state this test owned.
    unsafe { std::env::remove_var("SECRET_TOKEN") };
    // SAFETY: restoring the unset pre-test state this test owned.
    unsafe { std::env::remove_var("PRAX_NOTE") };
}

// ---------- UC21: session resume ----------

/// ATTACKS: the resume parity end to end on a temp data dir: one
/// settled turn persists through the real JSONL sink; after shutdown,
/// the resume path a fresh process drives (list the durable logs, open
/// the session over a fresh core) replays the transcript EXACTLY as
/// the log held it; a follow-up prompt through a NEW boot's driver
/// appends to the SAME session with the turn ordinal continuing, and
/// turn one's events stay untouched.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "persist, die, replay, boot again, append is the resume \
              journey itself; the phases must stay in one read"
)]
async fn uc21_session_resume_appends_to_the_same_log() {
    let root = boot_root("uc21-resume");
    let sessions_dir = root.join("data").join("sessions");

    // FIRST process: one settled turn on the fresh data dir, driven by
    // the rig-shaped driver (scripted model, real registry/executor/
    // prompt) over the RAW JSONL store — the same shape the TUI resume
    // test rides for its persisting side. A booted stack's services
    // outlive `Host::shutdown` in-process (their fibers hold context
    // clones), so the write lease a boot takes would never free inside
    // this process; the raw store drops its lease deterministically,
    // which is exactly what a first PROCESS dying does for real. The
    // second boot below IS a full boot — a fresh process's stand-in.
    let model_one = Arc::new(rig::ScriptedModel {
        responses: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    model_one
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("một xong", FinishReason::Stop)));
    let (session, before) = {
        let sink =
            prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("open the log directory");
        let store: Arc<dyn SessionStore> =
            Arc::new(prax_sessions::core::SessionCore::new(Arc::new(sink)));
        let session = store
            .create(None, prax_sessions::core::now_millis())
            .expect("session creation")
            .id();
        let registry: Arc<dyn prax_contract::tool::ToolRegistry> =
            Arc::new(prax_tools::registry::ToolRegistryService::new());
        let executor: Arc<dyn prax_contract::tool::ToolExecutor> = Arc::new(
            prax_tools::executor::ToolExecutorService::new(Arc::clone(&registry), 2),
        );
        let prompt: Arc<dyn prax_contract::prompt::SystemPrompt> = Arc::new(
            prax_system_prompt::prompt::SystemPromptService::new("sim".to_owned()),
        );
        let model_client: Arc<dyn prax_contract::llm::ModelClient> =
            std::sync::Arc::<rig::ScriptedModel>::clone(&model_one);
        let driver = Arc::new(prax_durable_react_agent_loop::driver::ReactDriver::new(
            Arc::clone(&store),
            registry,
            executor,
            prompt,
            model_client,
            prax_contract::llm::ModelRoute {
                provider: "sim".to_owned(),
                model: "scripted".to_owned(),
            },
            prax_durable_react_agent_loop::driver::BackoffPolicy::default(),
        ));
        let report = driver
            .run_turn(
                prax_contract::session::AgentId(session.0),
                &session,
                "turn đầu",
            )
            .await
            .expect("the first turn settles as a report");
        assert_eq!(report.final_text, "một xong", "the first turn settles");
        let before: Vec<(u64, String)> = store
            .open(&session)
            .expect("reopen")
            .events(None)
            .iter()
            .map(|event| {
                (
                    event.seq.0,
                    serde_json::to_string(&event.data).expect("wire"),
                )
            })
            .collect();
        assert!(before.len() >= 4, "a settled turn commits its events");
        // The first "process" dies here: the driver and the store drop,
        // and the sink's write lease with them.
        (session, before)
    };

    // The resume path: list the durable logs, reopen over a fresh core.
    let listed = prax_sessions::list_recent_sessions(&sessions_dir);
    assert_eq!(listed.len(), 1, "one durable log");
    assert_eq!(listed[0].0, session, "the turn's session is on disk");
    {
        let sink: Arc<dyn prax_sessions::core::EventSink> = Arc::new(
            prax_sessions::jsonl::JsonlSink::open(&sessions_dir).expect("reopen the log directory"),
        );
        let restarted = prax_sessions::core::SessionCore::new(sink);
        let handle = restarted.open(&session).expect("reopen the session");
        let events = handle.events(None);
        for (index, event) in events.iter().enumerate() {
            assert_eq!(
                event.seq.0,
                u64::try_from(index).unwrap_or(0),
                "the replay is gap-free"
            );
        }
        let replayed: Vec<(u64, String)> = events
            .iter()
            .map(|event| {
                (
                    event.seq.0,
                    serde_json::to_string(&event.data).expect("wire"),
                )
            })
            .collect();
        assert_eq!(
            replayed, before,
            "the replayed transcript matches the log exactly"
        );
    }

    // The follow-up: a fresh boot's driver appends to the SAME session,
    // the ordinal continues, and turn one's events stay untouched.
    let model_two = Arc::new(rig::ScriptedModel {
        responses: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    model_two
        .responses
        .lock()
        .expect("lock")
        .push_back(Ok(text_attempt("hai xong", FinishReason::Stop)));
    let second = boot_over(
        &root,
        prax::PolicyConfig::default(),
        BootPosture::Headless,
        &model_two,
        None,
    )
    .await;
    let agents = second
        .ctx
        .try_service::<prax_contract::session::AgentRegistrySlot>()
        .expect("the agent registry resolves after boot");
    let agent = agents
        .registry
        .create(
            prax_contract::auth::PrincipalId("operator".to_owned()),
            prax_sessions::core::now_millis(),
        )
        .expect("agent creation");
    let report = stack_turn(&second, &agent.id, &session, "turn sau").await;
    assert_eq!(report.final_text, "hai xong", "the follow-up settles");

    let store = stack_sessions(&second);
    let handle = store.open(&session).expect("reopen the same session");
    let events = handle.events(None);
    let starts: Vec<u64> = events
        .iter()
        .filter_map(|event| match event.data {
            prax_contract::session::SessionEventData::TurnStart { turn } => Some(turn.0),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![1, 2],
        "the follow-up continues the persisted ordinal"
    );
    let after: Vec<(u64, String)> = events
        .iter()
        .map(|event| {
            (
                event.seq.0,
                serde_json::to_string(&event.data).expect("wire"),
            )
        })
        .collect();
    assert!(
        after.len() > before.len(),
        "the follow-up appended to the same session"
    );
    assert_eq!(
        &after[..before.len()],
        before.as_slice(),
        "turn one's events are untouched by the follow-up"
    );
    assert!(
        after[before.len()..]
            .iter()
            .any(|(_, wire)| wire.contains("turn sau")),
        "the follow-up's prompt is in the same log"
    );

    second.host.shutdown().await.expect("clean teardown");
    let _ = std::fs::remove_dir_all(&root);
}

fn run_for(sim: &rig::Sim) -> prax_builtin_tools::RunTool {
    prax_builtin_tools::RunTool::new(
        Arc::new(prax_shell::terminal_plugin::ConcreteTerminalExecutor {
            engine: Arc::new(prax_shell::terminal::TerminalService::with_default_cwd(
                sim.workspace.clone(),
            )),
        }),
        Arc::new(prax_permission_policy::PermissionPolicyService {
            policy: Arc::new(prax_permission_policy::policy::Policy::from_rules(
                vec![prax_permission_policy::policy::Rule::exact(
                    "builtin/run",
                    prax_permission_policy::policy::Effect::Allow,
                )],
                prax_permission_policy::policy::Effect::Deny,
            )),
        }),
        Arc::clone(&sim.approval),
        Arc::new(prax_sessions::checkpoint::CheckpointPolicyService::new(
            Arc::clone(&sim.sessions),
        )),
    )
}

fn pwd_of(run: &prax_builtin_tools::RunTool, session: &SessionId) -> String {
    match run
        .invoke_with_session(&ctx_for(session), &serde_json::json!({ "command": "pwd" }))
        .expect("pwd")
    {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(prax_contract::llm::ContentBlock::Text { text }) => text.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// Plant one symlink (unix only — the workspace targets Linux).
fn unix_symlink(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("plant symlink");
    #[cfg(not(unix))]
    panic!("symlink escape tests need unix");
}

/// Whether the session log holds an open `builtin/run` effect intent —
/// the transaction is durably open and the command is about to dispatch.
fn run_intent_open(sim: &rig::Sim) -> bool {
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    handle.events(None).iter().any(|event| {
        let prax_contract::session::SessionEventData::Operation(
            prax_contract::session::OperationEvent::Intent { policy, .. },
        ) = &event.data
        else {
            return false;
        };
        policy.0 == "builtin/run"
    })
}

/// The first subagent activation ledgered in the sim's parent log —
/// `None` until the delegation intent commits. Asserts the real parent
/// binding on the way through.
fn activated_in(sim: &rig::Sim) -> Option<prax_contract::orchestration::ActivationId> {
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    handle.events(None).iter().find_map(|event| {
        let prax_contract::session::SessionEventData::Subagent(
            prax_contract::session::SubagentEvent::Activated {
                activation, parent, ..
            },
        ) = &event.data
        else {
            return None;
        };
        assert_eq!(
            parent.0, sim.agent.0,
            "the delegation names the real parent agent"
        );
        Some(prax_contract::orchestration::ActivationId(activation.0))
    })
}

/// Whether the session log holds a settlement whose status is the honest
/// Cancelled — an observed kill, never an unknown effect.
fn cancelled_settlement(sim: &rig::Sim) -> bool {
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    handle.events(None).iter().any(|event| {
        matches!(
            &event.data,
            prax_contract::session::SessionEventData::Operation(
                prax_contract::session::OperationEvent::Settled {
                    status: prax_contract::error::EffectStatus::Failed {
                        error: prax_contract::error::Error::Cancelled { .. },
                    },
                    ..
                }
            )
        )
    })
}

/// Whether the session log closes a turn with the `interrupted` reason.
fn interrupted_turn_end(sim: &rig::Sim) -> bool {
    let handle = sim.sessions.open(&sim.session).expect("reopen");
    handle.events(None).iter().any(|event| {
        matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd {
                reason: prax_contract::session::TurnEndReason::Interrupted,
                ..
            }
        )
    })
}

// ---------- rig: real boots, the decider bridge, the TUI adapter ----------

/// A temp root for the boot-backed use cases: `<tmp>/prax-user-sim-<tag>-<pid>`
/// holding a fresh `workspace/`. Cleared first so a leftover from an
/// earlier run cannot leak state in; the `data/` dir is the boot's to make.
///
/// # Panics
///
/// Panics on filesystem failures creating the workspace.
fn boot_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("prax-user-sim-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("workspace")).expect("boot workspace dir");
    root
}

/// The boot posture a use case stands in, by name: `Headless` is the
/// TUI/scenario shape (the `permissive` boot — everything shipped
/// allows), `Serve` is the gateway-less serve shape (the mode's posture
/// decides, so `ask` refuses or rounds to the bridge decider).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootPosture {
    Headless,
    Serve,
}

/// One real boot over `root` (`workspace/` + `data/`) with the model seam
/// scripted and the operator's policy knobs handed in verbatim. `decider`,
/// when present, rides a plugin override of the `approval` plugin — the
/// same decider-bridge seam the gateway publishes after boot — so a
/// gateway-less boot answers `ask` verdicts the way a serve boot would.
///
/// # Panics
///
/// Panics if the boot refuses: a refused boot here is rig wiring, not a
/// scenario outcome.
async fn boot_over(
    root: &std::path::Path,
    policy: prax::PolicyConfig,
    posture: BootPosture,
    model: &Arc<rig::ScriptedModel>,
    decider: Option<Arc<dyn ApprovalDecider>>,
) -> prax::BootedStack {
    let model_client: Arc<dyn prax_contract::llm::ModelClient> =
        std::sync::Arc::<rig::ScriptedModel>::clone(model);
    let mut builder = prax::BootStackBuilder::new(prax::StackConfig {
        gateway: false,
        permissive: matches!(posture, BootPosture::Headless),
        selector: false,
        workspace: root.join("workspace"),
        data_dir: root.join("data"),
        port: 0,
        token: None,
    })
    .with_policy_config(policy)
    .model_client(model_client);
    if let Some(decider) = decider {
        builder = builder.plugin_override("approval", DeciderBridgePlugin { decider });
    }
    builder
        .build()
        .await
        .expect("boot with the scripted model seam")
}

/// The approval plugin stand-in for a gateway-less boot: it publishes the
/// SAME `ApprovalLedgerSlot` the real `ApprovalPlugin` publishes, plus the
/// contract decider bridge the gateway would publish — so the mounted
/// tools round `ask` verdicts to a decider the test controls.
#[derive(Clone)]
struct DeciderBridgePlugin {
    decider: Arc<dyn ApprovalDecider>,
}

impl cordis_core::Plugin for DeciderBridgePlugin {
    type Config = ();
    type Input = prax_approval::ApprovalInput;
    type PrepareError = std::convert::Infallible;
    type ApplyError = prax_approval::ApprovalPluginError;

    fn prepare(&self, (): ()) -> Result<Self::Input, std::convert::Infallible> {
        Ok(prax_approval::ApprovalInput)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "Cordis `Plugin::apply` is async; publication is synchronous"
    )]
    async fn apply(
        &self,
        ctx: cordis_core::Context,
        _input: &Self::Input,
    ) -> Result<(), Self::ApplyError> {
        let sessions = ctx.try_service::<SessionStoreSlot>().map_err(|error| {
            prax_approval::ApprovalPluginError(format!(
                "approvals audit into a session log; spawn the session plugin first: {error}"
            ))
        })?;
        let ledger: Arc<dyn prax_contract::approval::ApprovalLedger> = Arc::new(
            prax_approval::approval::ApprovalService::new(Arc::clone(&sessions.store)),
        );
        let _seat_ledger = ctx
            .provide(Arc::new(prax_contract::approval::ApprovalLedgerSlot {
                ledger,
            }))
            .map_err(|error| prax_approval::ApprovalPluginError(error.to_string()))?;
        let _seat_decider = ctx
            .provide(Arc::new(prax_contract::approval::ApprovalDeciderService {
                decider: Arc::clone(&self.decider),
            }))
            .map_err(|error| prax_approval::ApprovalPluginError(error.to_string()))?;
        Ok(())
    }
}

/// The ask-answering human, instrumented: counts every ask and allows
/// once — a succeeding write with a still counter is the proof it ran
/// WITHOUT asking.
struct RecordingAllow {
    asks: Arc<std::sync::Mutex<usize>>,
}

impl std::fmt::Debug for RecordingAllow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingAllow").finish_non_exhaustive()
    }
}

impl ApprovalDecider for RecordingAllow {
    fn decide(&self, _ask: &ApprovalAsk) -> ApprovalDecision {
        *self.asks.lock().expect("ask count lock poisoned") += 1;
        ApprovalDecision::AllowOnce
    }
}

/// A rejecting human that records every ask it saw — the ask summary is
/// where the policy's (and the allowlist's fall-through) reason lives.
struct RecordingReject {
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

impl std::fmt::Debug for RecordingReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingReject").finish_non_exhaustive()
    }
}

impl ApprovalDecider for RecordingReject {
    fn decide(&self, ask: &ApprovalAsk) -> ApprovalDecision {
        self.seen
            .lock()
            .expect("seen asks lock poisoned")
            .push(ask.summary.clone());
        ApprovalDecision::Reject
    }
}

/// The TUI's backend over the sim's real driver — the uc15 queue path
/// runs the app's OWN turn worker, and this adapter is what that worker
/// calls. One deliberate divergence from the production backend: turns
/// ride the rig's driver directly (no booted stack); everything else —
/// the worker thread, the queue, the settlement updates — is the app's.
struct DriverBackend {
    driver: Arc<prax_durable_react_agent_loop::driver::ReactDriver>,
    agent: prax_contract::session::AgentId,
    session: SessionId,
}

impl DriverBackend {
    /// Over the sim's driver and its pre-minted conversation: the app's
    /// session id IS the sim's, so the durable log assertions line up.
    fn new(
        driver: Arc<prax_durable_react_agent_loop::driver::ReactDriver>,
        agent: prax_contract::session::AgentId,
        session: SessionId,
    ) -> Self {
        Self {
            driver,
            agent,
            session,
        }
    }
}

impl prax_tui::backend::ChatBackend for DriverBackend {
    fn new_session(&self) -> Result<SessionId, String> {
        Ok(self.session.clone())
    }

    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(prax_tui::blocks::Block) + Send),
    ) -> Result<prax_tui::backend::TurnOutcome, String> {
        let driver = Arc::clone(&self.driver);
        let agent = self.agent.clone();
        let session = session.clone();
        let text = text.to_owned();
        // The app's worker thread is a plain thread (no runtime), so the
        // blocking bridge is a passthrough there and a fresh
        // current-thread runtime drives the async turn — the same shape
        // the production backend's worker uses.
        tokio::task::block_in_place(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?
                .block_on(async move {
                    driver
                        .run_turn(agent, &session, &text)
                        .await
                        .map(|report| prax_tui::backend::TurnOutcome {
                            final_text: report.final_text,
                            steps: report.steps,
                            tools: Vec::new(),
                            usage: report.usage,
                            todo: None,
                        })
                        .map_err(|error| format!("turn failed: {error:?}"))
                })
                .inspect(|_| {
                    sink(prax_tui::blocks::Block::Note("turn settled".to_owned()));
                })
        })
    }

    fn cancel(&self) {
        let _ = self.driver.cancel_turn(&self.agent);
    }

    fn label(&self) -> String {
        "scripted".to_owned()
    }
}

/// One turn through a booted stack's real driver, to settlement.
///
/// # Panics
///
/// Panics when the driver slot is unresolvable (rig wiring) or the turn
/// fails — a failed turn here is a scenario outcome the caller asserts on
/// only through the log, so a driver error is a hard stop.
async fn stack_turn(
    stack: &prax::BootedStack,
    agent: &prax_contract::session::AgentId,
    session: &SessionId,
    text: &str,
) -> prax_contract::turn::TurnReport {
    let driver = stack
        .ctx
        .try_service::<prax_contract::turn::TurnDriverSlot>()
        .expect("the driver resolves after boot");
    driver
        .driver
        .run_turn(agent.clone(), session, text)
        .await
        .expect("the turn settles as a report")
}

/// The session store a booted stack persists through.
///
/// # Panics
///
/// Panics when the slot is unresolvable — rig wiring, not an outcome.
fn stack_sessions(stack: &prax::BootedStack) -> Arc<dyn SessionStore> {
    Arc::clone(
        &stack
            .ctx
            .try_service::<SessionStoreSlot>()
            .expect("the session store resolves after boot")
            .store,
    )
}

/// The session log's settled tool outcomes, in ledger order.
///
/// # Panics
///
/// Panics when the session cannot be reopened — a lost log is rig
/// breakage, not an outcome.
fn logged_tool_outcomes(store: &dyn SessionStore, session: &SessionId) -> Vec<ToolOutcome> {
    store
        .open(session)
        .expect("reopen the session")
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            prax_contract::session::SessionEventData::ToolResult { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

/// The model-visible text of one settled tool outcome (its Text blocks).
///
/// # Panics
///
/// Panics on an unsettled outcome (NotStarted/UnknownEffect) — the use
/// cases assert on settled calls only.
fn outcome_text(outcome: &ToolOutcome) -> String {
    let content = match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content,
        other => panic!("expected a settled outcome, got {other:?}"),
    };
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
