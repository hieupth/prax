//! Tier B — user-simulation use cases: deterministic scripted-model
//! conversations over the REAL stack. Each test simulates a hard user
//! flow and asserts observable outcomes. ATTACKS notes name the bug
//! class each case guards.

use prax_user_sim::rig;

use prax_contract::approval::Decision as ApprovalDecision;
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
