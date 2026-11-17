//! Bash tool guard chain: permission → approval → ledger → terminal.

use std::sync::Arc;

use prax_approval::approval::ApprovalService;
use prax_contract::tool::ToolOutcome;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{InMemorySink, SessionCore, now_millis};
use prax_shell::bash::{Always, ApprovalDecision, BashTool};
use prax_shell::terminal::TerminalService;

/// One rig = one session core, one session, one fully wired tool: the
/// ledger and the session must share the same store.
fn rig(policy: Policy, decider: Always) -> (BashTool, prax_contract::session::SessionId) {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let tool = BashTool::new(
        Arc::new(TerminalService::default()),
        Arc::new(policy),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    tool.attach_decider(Arc::new(decider));
    (tool, session)
}

fn allow_bash() -> Policy {
    Policy::from_rules(
        vec![Rule::exact("tool-shell/bash", Effect::Allow)],
        Effect::Deny,
    )
}

fn ask_bash() -> Policy {
    Policy::from_rules(
        vec![Rule::exact("tool-shell/bash", Effect::Ask)],
        Effect::Deny,
    )
}

#[test]
fn allowed_command_settles_succeeded_with_receipt() {
    let (tool, session) = rig(allow_bash(), Always(ApprovalDecision::AllowOnce));
    let outcome = tool.invoke_for(
        &session,
        &serde_json::json!({ "command": "echo guard-chain" }),
    );
    let ToolOutcome::Succeeded { content, .. } = &outcome else {
        panic!("expected success, got {outcome:?}");
    };
    let text = format!("{content:?}");
    assert!(text.contains("guard-chain"), "output flows back: {text}");
}

#[test]
fn denied_policy_means_not_started() {
    let (tool, session) = rig(Policy::read_only(), Always(ApprovalDecision::AllowOnce));
    let outcome = tool.invoke_for(&session, &serde_json::json!({ "command": "ls" }));
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "deny never dispatches: {outcome:?}"
    );
}

#[test]
fn ask_with_rejecting_decider_means_not_started() {
    let (tool, session) = rig(ask_bash(), Always(ApprovalDecision::Reject));
    let outcome = tool.invoke_for(&session, &serde_json::json!({ "command": "rm -rf x" }));
    assert!(matches!(outcome, ToolOutcome::Failed { .. }));
}

#[test]
fn non_zero_exit_settles_failed_with_output() {
    let (tool, session) = rig(allow_bash(), Always(ApprovalDecision::AllowOnce));
    let outcome = tool.invoke_for(
        &session,
        &serde_json::json!({ "command": "echo oops; exit 3" }),
    );
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "exit 3 is a failure: {outcome:?}"
    );
}

#[test]
fn timeout_settles_failed_not_unknown() {
    let (tool, session) = rig(allow_bash(), Always(ApprovalDecision::AllowOnce));
    let outcome = tool.invoke_for(
        &session,
        &serde_json::json!({ "command": "sleep 20", "timeout_ms": 200 }),
    );
    assert!(
        matches!(outcome, ToolOutcome::Failed { .. }),
        "a timeout we caused is a failure, not an unknown: {outcome:?}"
    );
}

#[test]
fn ledger_records_the_transaction() {
    let sessions = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session");
    let tool = BashTool::new(
        Arc::new(TerminalService::default()),
        Arc::new(allow_bash()),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
    );
    tool.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    tool.invoke_for(&session.id(), &serde_json::json!({ "command": "true" }));

    let events = sessions.open(&session.id()).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags,
        vec![
            "operation/intent".to_owned(),
            "operation/dispatched".to_owned(),
            "operation/settled".to_owned()
        ],
        "the full transaction is durable: {tags:?}"
    );
}
