//! File tools: confinement (lexical + no-follow walk), atomicity,
//! ambiguity refusal, and the write/edit checkpoint ledger.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use prax_builtin_tools::{EditTool, ReadTool, ViewTool, WorkspaceRoot, WriteTool, register_all};
use prax_contract::error::{EffectStatus, Error};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{OperationEvent, SessionEventData, SessionId};
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore};
// The registry's `ToolImpl` re-exports the contract trait.
use prax_tools::registry::{ToolImpl, ToolRegistryService};

fn temp_root(tag: &str) -> WorkspaceRoot {
    let dir = std::env::temp_dir().join(format!("prax-files-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    WorkspaceRoot::new(dir)
}

/// An OUTSIDE-the-workspace host directory the symlink attacks point at.
fn outside_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-files-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("outside dir");
    dir
}

fn unix_symlink(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("plant symlink");
    #[cfg(not(unix))]
    panic!("symlink confinement tests need unix");
}

/// A materialized workspace directory (`temp_root` only names it — the
/// write tool creates parents lazily, but planted files and links need
/// the dir first).
fn planted_root(tag: &str) -> WorkspaceRoot {
    let root = temp_root(tag);
    std::fs::create_dir_all(root.as_path()).expect("workspace dir");
    root
}

fn read_of(root: &WorkspaceRoot) -> ReadTool {
    ReadTool::new(root.clone())
}

// FINAL SHAPES: the ledger rides the session context, exactly like run.
fn write_of(root: &WorkspaceRoot, rig: &Rig) -> WriteTool {
    WriteTool::new(root.clone(), Arc::clone(&rig.checkpoint))
}

fn edit_of(root: &WorkspaceRoot, rig: &Rig) -> EditTool {
    EditTool::new(root.clone(), Arc::clone(&rig.checkpoint))
}

fn call(tool: &WriteTool, rig: &Rig, arguments: &serde_json::Value) -> ToolOutcome {
    tool.invoke_with_session(&ctx(&rig.session), arguments)
        .expect("write handles session-aware calls")
}

fn call_edit(tool: &EditTool, rig: &Rig, arguments: &serde_json::Value) -> ToolOutcome {
    tool.invoke_with_session(&ctx(&rig.session), arguments)
        .expect("edit handles session-aware calls")
}

/// The refusal must name the boundary — never a success, never host
/// bytes, never an io error that would hint the call got through.
fn refused_outside_root(outcome: &ToolOutcome, what: &str) {
    let ToolOutcome::Failed { content, .. } = outcome else {
        panic!("{what} must be refused, got {outcome:?}");
    };
    let text = match content.first() {
        Some(ContentBlock::Text { text }) => text,
        other => panic!("{what}: no diagnostic text, got {other:?}"),
    };
    assert!(
        text.contains("escapes the workspace root"),
        "{what} must name the boundary: {text}"
    );
    assert!(
        !text.contains("HOST SECRET"),
        "{what} must never surface host bytes: {text}"
    );
}

// ---------- the checkpoint rig (ledger assertions) ----------

struct Rig {
    sessions: Arc<SessionCore>,
    checkpoint: Arc<CheckpointPolicyService>,
    session: SessionId,
}

fn rig() -> Rig {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions = Arc::new(SessionCore::new(sink));
    let session = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session")
        .id();
    Rig {
        checkpoint: Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions))),
        sessions,
        session,
    }
}

/// The executor's per-call context for a direct session-aware call.
fn ctx(session: &SessionId) -> ToolContext {
    ToolContext {
        session: SessionId(session.0),
        agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

/// The external-effect ledger entries of the rig's session, in order.
fn operation_events(rig: &Rig) -> Vec<OperationEvent> {
    rig.sessions
        .open(&rig.session)
        .expect("session opens")
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::Operation(operation) => Some(operation),
            _ => None,
        })
        .collect()
}

/// FNV-1a (64-bit) computed independently of the implementation.
fn fnv1a64_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

// ---------- confinement ----------

#[test]
fn write_then_read_round_trips() {
    let root = temp_root("rw");
    let rig = rig();
    call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "a.txt", "content": "hello" }),
    );
    let outcome = read_of(&root).invoke(serde_json::json!({ "path": "a.txt" }));
    let ToolOutcome::Succeeded { content, .. } = outcome else {
        panic!("read failed");
    };
    assert!(format!("{content:?}").contains("hello"));
}

#[test]
fn escaping_paths_are_refused() {
    let root = temp_root("escape");
    let rig = rig();
    for evil in ["../outside.txt", "a/../../b.txt"] {
        let outcome = call(
            &write_of(&root, &rig),
            &rig,
            &serde_json::json!({ "path": evil, "content": "x" }),
        );
        let ToolOutcome::Failed {
            error: Error::SecurityDenied { .. },
            ..
        } = outcome
        else {
            panic!("escape `{evil}` must be refused");
        };
    }
}

/// RT-5 (red-team): every fs call FOLLOWS symlinks, so a symlinked
/// DIRECTORY planted inside the workspace (by a clone, or by
/// `builtin/run`'s `ln -s`) used to let `create_dir_all`/`fs::write`
/// land files outside the root and read serve host bytes. `resolve()`
/// walks the candidate component by component and refuses ANY
/// symlinked one; nothing lands outside, nothing is served.
#[test]
fn symlinked_dir_component_is_refused_for_write_and_read() {
    let root = planted_root("symlink-dir");
    let outside = outside_dir("symlink-outside");
    std::fs::write(outside.join("secret.txt"), "HOST SECRET").expect("plant host file");
    unix_symlink(&outside, &root.as_path().join("link"));

    let rig = rig();
    // Write through the symlinked directory component.
    let outcome = call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "link/planted.txt", "content": "escape" }),
    );
    refused_outside_root(&outcome, "write through a symlinked dir");
    assert!(
        !outside.join("planted.txt").exists(),
        "nothing landed outside the root"
    );
    // Read through the same component must refuse, not serve host bytes.
    let outcome = read_of(&root).invoke(serde_json::json!({ "path": "link/secret.txt" }));
    refused_outside_root(&outcome, "read through a symlinked dir");

    let _ = std::fs::remove_dir_all(&outside);
}

/// RT-5: the FINAL symlinked file target (refused since the first hunt
/// wave) AND a host file reached THROUGH a symlinked directory (the
/// component-walk gap) must both refuse for read and view.
#[test]
fn symlinked_file_target_is_refused_for_read_and_view() {
    let root = planted_root("symlink-file");
    let outside = outside_dir("symlink-file-outside");
    std::fs::write(outside.join("secret.txt"), "HOST SECRET\n").expect("plant host file");
    unix_symlink(
        &outside.join("secret.txt"),
        &root.as_path().join("link.txt"),
    );
    unix_symlink(&outside, &root.as_path().join("dir-link"));

    let read = read_of(&root);
    let view = ViewTool::new(root.as_path());

    // Final-component symlink: stays refused (first-hunt regression).
    refused_outside_root(
        &read.invoke(serde_json::json!({ "path": "link.txt" })),
        "read of a symlinked file target",
    );
    refused_outside_root(
        &view.invoke(serde_json::json!({ "path": "link.txt" })),
        "view of a symlinked file target",
    );
    // A host file reached THROUGH the symlinked directory: refused too.
    refused_outside_root(
        &read.invoke(serde_json::json!({ "path": "dir-link/secret.txt" })),
        "read through a symlinked dir",
    );
    refused_outside_root(
        &view.invoke(serde_json::json!({ "path": "dir-link/secret.txt" })),
        "view through a symlinked dir",
    );

    let _ = std::fs::remove_dir_all(&outside);
}

// ---------- edit semantics ----------

#[test]
fn ambiguous_edit_refuses_instead_of_guessing() {
    let root = temp_root("edit");
    let rig = rig();
    call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "twice.txt", "content": "same same" }),
    );
    let outcome = call_edit(
        &edit_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "twice.txt", "old": "same", "new": "once" }),
    );
    let ToolOutcome::Failed { .. } = outcome else {
        panic!("two matches must refuse");
    };
    // The file is untouched.
    let recheck = read_of(&root).invoke(serde_json::json!({ "path": "twice.txt" }));
    assert!(format!("{recheck:?}").contains("same same"));
}

#[test]
fn unique_edit_applies_atomically() {
    let root = temp_root("edit-unique");
    let rig = rig();
    call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "code.rs", "content": "fn main() { todo!() }" }),
    );
    let outcome = call_edit(
        &edit_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "code.rs", "old": "todo!()", "new": "unimplemented!()" }),
    );
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    let recheck = read_of(&root).invoke(serde_json::json!({ "path": "code.rs" }));
    assert!(format!("{recheck:?}").contains("unimplemented!()"));
}

// ---------- the checkpoint ledger (contract consistency with run) ----------

/// Only `builtin/run` used to wrap its external effect in the
/// checkpoint transaction; a write moved bytes with NO intent, no
/// dispatch marker, and no receipt. The ledger must carry the whole
/// transaction: intent (bound to the exact payload digest), dispatched,
/// settled succeeded with a receipt — and the outcome's provenance must
/// trace to the ledger operation.
#[test]
fn write_settles_the_checkpoint_ledger() {
    let root = temp_root("ledger-write");
    let rig = rig();
    let outcome = call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "a.txt", "content": "hello" }),
    );
    let ToolOutcome::Succeeded { provenance, .. } = &outcome else {
        panic!("write succeeded, got {outcome:?}");
    };
    assert!(
        provenance.operation.is_some(),
        "the receipt traces to the ledger operation: {provenance:?}"
    );
    assert!(root.as_path().join("a.txt").exists(), "the bytes landed");

    let ops = operation_events(&rig);
    assert_eq!(ops.len(), 3, "intent, dispatched, settled: {ops:?}");
    let expected_hash = fnv1a64_hex("a.txt\0hello");
    let operation = match &ops[0] {
        OperationEvent::Intent {
            operation,
            input_hash,
            ..
        } => {
            assert_eq!(
                input_hash, &expected_hash,
                "the intent binds the exact path+content payload"
            );
            operation.clone()
        }
        other => panic!("first ledger event is the intent, got {other:?}"),
    };
    assert!(
        matches!(&ops[1], OperationEvent::Dispatched { operation: dispatched } if *dispatched == operation),
        "the same operation dispatched: {:?}",
        ops[1]
    );
    match &ops[2] {
        OperationEvent::Settled {
            operation: settled,
            status,
        } => {
            assert_eq!(settled, &operation, "the same operation settled");
            let EffectStatus::Succeeded { receipt } = status else {
                panic!("a landed write settles succeeded, got {status:?}");
            };
            assert_eq!(receipt.kind, "write", "the receipt names the effect");
            assert_eq!(
                receipt.evidence,
                serde_json::json!({ "bytes": 5 }),
                "the receipt carries the evidence"
            );
        }
        other => panic!("third ledger event is the settlement, got {other:?}"),
    }
}

/// Same transaction for edit: intent bound to path+old+new, dispatched,
/// settled succeeded with an edit receipt — only the rewritten span is
/// the external effect.
#[test]
fn edit_settles_the_checkpoint_ledger() {
    let root = planted_root("ledger-edit");
    std::fs::write(root.as_path().join("code.rs"), "fn main() { todo!() }").expect("seed file");
    let rig = rig();
    let outcome = call_edit(
        &edit_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "code.rs", "old": "todo!()", "new": "unimplemented!()" }),
    );
    let ToolOutcome::Succeeded { provenance, .. } = &outcome else {
        panic!("edit succeeded, got {outcome:?}");
    };
    assert!(
        provenance.operation.is_some(),
        "the receipt traces to the ledger operation: {provenance:?}"
    );
    let recheck = std::fs::read_to_string(root.as_path().join("code.rs")).expect("recheck");
    assert!(
        recheck.contains("unimplemented!()"),
        "the span was replaced"
    );

    let ops = operation_events(&rig);
    assert_eq!(ops.len(), 3, "intent, dispatched, settled: {ops:?}");
    let expected_hash = fnv1a64_hex("code.rs\0todo!()\0unimplemented!()");
    let operation = match &ops[0] {
        OperationEvent::Intent {
            operation,
            input_hash,
            ..
        } => {
            assert_eq!(
                input_hash, &expected_hash,
                "the intent binds the exact path+old+new payload"
            );
            operation.clone()
        }
        other => panic!("first ledger event is the intent, got {other:?}"),
    };
    assert!(
        matches!(&ops[1], OperationEvent::Dispatched { operation: dispatched } if *dispatched == operation),
        "the same operation dispatched: {:?}",
        ops[1]
    );
    match &ops[2] {
        OperationEvent::Settled {
            operation: settled,
            status,
        } => {
            assert_eq!(settled, &operation, "the same operation settled");
            let EffectStatus::Succeeded { receipt } = status else {
                panic!("a landed edit settles succeeded, got {status:?}");
            };
            assert_eq!(receipt.kind, "edit", "the receipt names the effect");
            assert_eq!(
                receipt.evidence,
                serde_json::json!({ "replaced": 1 }),
                "the receipt carries the evidence"
            );
        }
        other => panic!("third ledger event is the settlement, got {other:?}"),
    }
}

/// Contract change with the ledger: a session-less write/edit cannot
/// record its transaction anywhere, so plain `invoke` refuses as
/// invalid instead of silently skipping the ledger (run.rs's contract).
#[test]
fn write_and_edit_need_a_session_context() {
    let root = temp_root("session-less");
    let rig = rig();
    let outcome =
        write_of(&root, &rig).invoke(serde_json::json!({ "path": "a.txt", "content": "x" }));
    let ToolOutcome::Failed {
        error: Error::InvalidInput { .. },
        content,
    } = &outcome
    else {
        panic!("session-less write refuses as invalid, got {outcome:?}");
    };
    let text = match content.first() {
        Some(ContentBlock::Text { text }) => text,
        other => panic!("no diagnostic text, got {other:?}"),
    };
    assert!(text.contains("session"), "says what is missing: {text}");
    assert!(
        !root.as_path().join("a.txt").exists(),
        "nothing was written"
    );

    let outcome =
        edit_of(&root, &rig).invoke(serde_json::json!({ "path": "a.txt", "old": "a", "new": "b" }));
    assert!(
        matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                ..
            }
        ),
        "session-less edit refuses as invalid, got {outcome:?}"
    );
}

// ---------- registration ----------

#[test]
fn register_all_installs_three_tools() {
    let registry = ToolRegistryService::new();
    register_all(&registry, temp_root("register"), rig().checkpoint).expect("registers");
    let names: Vec<String> = registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert_eq!(
        names,
        vec!["builtin/edit", "builtin/read", "builtin/write"],
        "sorted namespace order: {names:?}"
    );
}
