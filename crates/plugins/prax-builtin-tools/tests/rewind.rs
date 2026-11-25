//! `builtin/rewind`: the BEFORE-snapshot restore loop — list, restore,
//! and the refusal on an already-rewound operation.

use std::sync::Arc;

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{RewindTool, WorkspaceRoot, WriteTool};
use prax_contract::error::EffectStatus;
use prax_contract::ledger::EffectLedger;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{
    OperationEvent, SessionEventData, SessionId, SessionStore, now_millis,
};
use prax_contract::tool::{ToolContext, ToolImpl, ToolOutcome};
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{InMemorySink, SessionCore};

struct Rig {
    sessions: Arc<dyn SessionStore>,
    checkpoint: Arc<CheckpointPolicyService>,
    session: SessionId,
    root: WorkspaceRoot,
}

fn rig(tag: &str) -> Rig {
    let sink: Arc<dyn prax_sessions::core::EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session = sessions.create(None, now_millis()).expect("session").id();
    Rig {
        checkpoint: Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
        sessions,
        session,
        root: temp_root(tag),
    }
}

fn temp_root(tag: &str) -> WorkspaceRoot {
    let dir = std::env::temp_dir().join(format!("prax-rewind-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The seed files are written before any tool call: the workspace
    // directory exists first (the write tool creates parents lazily,
    // but a pre-planted file needs the root now).
    std::fs::create_dir_all(&dir).expect("workspace dir");
    WorkspaceRoot::new(dir)
}

fn write_of(rig: &Rig) -> WriteTool {
    WriteTool::new(
        rig.root.clone(),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/write", Effect::Allow)],
                Effect::Deny,
            )),
        }),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    )
}

fn rewind_of(rig: &Rig) -> RewindTool {
    // An explicit binding: the unsized coercion to the seam trait
    // object happens at the binding, before the constructor call.
    let checkpoint = Arc::clone(&rig.checkpoint);
    let ledger: Arc<dyn EffectLedger> = checkpoint;
    RewindTool::new(Arc::clone(&rig.sessions), rig.root.clone(), ledger)
}

fn ctx(session: &SessionId) -> ToolContext {
    ToolContext {
        session: SessionId(session.0),
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

fn text_of(outcome: ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Succeeded { content, .. } => match content.first() {
            Some(ContentBlock::Text { text }) => text.clone(),
            other => panic!("no text block, got {other:?}"),
        },
        other => panic!("expected success, got {other:?}"),
    }
}

/// The settled-succeeded operation ids of the rig's session, ledger
/// order.
fn succeeded_operations(rig: &Rig) -> Vec<prax_contract::session::OperationId> {
    rig.sessions
        .open(&rig.session)
        .expect("session opens")
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::Operation(OperationEvent::Settled {
                operation,
                status: EffectStatus::Succeeded { .. },
            }) => Some(operation),
            _ => None,
        })
        .collect()
}

/// RED (pc2-rewind): the full loop — a write records the prior content
/// on its intent, the rewind lists it most-recent-first, and restoring
/// puts the file back to the recorded BEFORE bytes (with the durable
/// `Rewound` marker appended).
#[test]
fn rewind_restores_the_prior_content() {
    let rig = rig("restore");
    std::fs::write(rig.root.as_path().join("notes.txt"), "the original").expect("seed file");
    let write = write_of(&rig);
    let outcome = write
        .invoke_with_session(
            &ctx(&rig.session),
            &serde_json::json!({ "path": "notes.txt", "content": "overwritten" }),
        )
        .expect("write handles session-aware calls");
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    assert_eq!(
        std::fs::read_to_string(rig.root.as_path().join("notes.txt")).expect("read back"),
        "overwritten",
        "the write landed"
    );

    // LIST: the write shows up as rewritable, most recent first.
    let rewind = rewind_of(&rig);
    let listing = text_of(
        rewind
            .invoke_with_session(&ctx(&rig.session), &serde_json::json!({}))
            .expect("session-aware"),
    );
    assert!(
        listing.contains("1 rewritable file operation(s)"),
        "the listing counts the settled write: {listing}"
    );
    let operation = succeeded_operations(&rig)[0].0.to_string();
    assert!(
        listing.contains(&operation),
        "the listing names the operation id: {listing}"
    );

    // RESTORE: the file returns to its BEFORE content.
    let restored = text_of(
        rewind
            .invoke_with_session(
                &ctx(&rig.session),
                &serde_json::json!({ "operation": operation }),
            )
            .expect("session-aware"),
    );
    assert!(
        restored.contains("restored to its prior 12 bytes"),
        "the restore names what it put back: {restored}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.as_path().join("notes.txt")).expect("read back"),
        "the original",
        "the file holds its BEFORE content again"
    );
    // The durable marker: a Rewound event names the undone operation.
    let rewound: Vec<_> = rig
        .sessions
        .open(&rig.session)
        .expect("session opens")
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::Rewound { operation } => Some(operation),
            _ => None,
        })
        .collect();
    assert_eq!(rewound.len(), 1, "the marker is durable in the log");
}

/// RED (pc2-rewind): rewinding the SAME operation twice must refuse —
/// the second call would restore stale content over whatever landed
/// after the first rewind.
#[test]
fn rewind_of_an_already_rewound_operation_refuses() {
    let rig = rig("already");
    std::fs::write(rig.root.as_path().join("f.txt"), "before").expect("seed file");
    let write = write_of(&rig);
    let outcome = write
        .invoke_with_session(
            &ctx(&rig.session),
            &serde_json::json!({ "path": "f.txt", "content": "after" }),
        )
        .expect("write handles session-aware calls");
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    let operation = succeeded_operations(&rig)[0].0.to_string();

    let rewind = rewind_of(&rig);
    let arguments = serde_json::json!({ "operation": operation });
    let first = rewind
        .invoke_with_session(&ctx(&rig.session), &arguments)
        .expect("session-aware");
    assert!(
        matches!(first, ToolOutcome::Succeeded { .. }),
        "the first rewind restores, got {first:?}"
    );
    let second = rewind
        .invoke_with_session(&ctx(&rig.session), &arguments)
        .expect("session-aware");
    let ToolOutcome::Failed { content, .. } = second else {
        panic!("the second rewind must refuse, got {second:?}");
    };
    let text = match content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("no diagnostic text, got {other:?}"),
    };
    assert!(
        text.contains("not rewritable"),
        "the refusal says why the operation is off the menu: {text}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.root.as_path().join("f.txt")).expect("read back"),
        "before",
        "the refusal changed nothing"
    );
}
