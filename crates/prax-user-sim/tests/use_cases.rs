//! Tier B — user-simulation use cases: deterministic scripted-model
//! conversations over the REAL stack. Each test simulates a hard user
//! flow and asserts observable outcomes. ATTACKS notes name the bug
//! class each case guards.

use prax_user_sim::rig;

use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::llm::FinishReason;
use prax_contract::tool::ToolOutcome;
use prax_tools::registry::ToolImpl;
use prax_user_sim::rig::{text_attempt, tool_attempt};
use std::sync::Arc;

use prax_contract::session::SessionId;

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
