//! File tools: confinement (lexical + no-follow walk), atomicity,
//! ambiguity refusal, and the write/edit checkpoint ledger.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{Always, EditTool, ReadTool, ViewTool, WorkspaceRoot, WriteTool};
use prax_contract::approval::Decision as ApprovalDecision;
use prax_contract::error::{EffectStatus, Error};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{OperationEvent, SessionEventData, SessionId, SessionStore};
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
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
// The fixtures' policy ALLOWS the two mutations outright (headless
// posture semantics), so the tests below exercise the effect and
// confinement mechanics; the guard chain itself is exercised by the
// `ask` tests at the bottom.

/// A policy that allows the two persistent mutations outright — the
/// headless posture's treatment of the shipped file tools.
fn allow_mutations() -> Arc<PermissionPolicyService> {
    Arc::new(PermissionPolicyService {
        policy: Arc::new(Policy::from_rules(
            vec![
                Rule::exact("builtin/write", Effect::Allow),
                Rule::exact("builtin/edit", Effect::Allow),
            ],
            Effect::Deny,
        )),
    })
}

/// A policy that ASKS for the two persistent mutations — the serve
/// posture's treatment of the shipped file tools.
fn ask_mutations() -> Arc<PermissionPolicyService> {
    Arc::new(PermissionPolicyService {
        policy: Arc::new(Policy::from_rules(
            vec![
                Rule::exact("builtin/write", Effect::Ask),
                Rule::exact("builtin/edit", Effect::Ask),
            ],
            Effect::Deny,
        )),
    })
}

fn write_of(root: &WorkspaceRoot, rig: &Rig) -> WriteTool {
    WriteTool::new(
        root.clone(),
        allow_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    )
}

fn edit_of(root: &WorkspaceRoot, rig: &Rig) -> EditTool {
    EditTool::new(
        root.clone(),
        allow_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    )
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
    sessions: Arc<dyn SessionStore>,
    checkpoint: Arc<CheckpointPolicyService>,
    session: SessionId,
}

fn rig() -> Rig {
    let sink: Arc<dyn EventSink> = Arc::new(InMemorySink::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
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

/// An in-memory sink whose Nth `append_lines` call is refused once — a
/// transient backend failure, deterministic ledger-step injection for
/// the transaction tests (append order: session header, intent,
/// dispatched, settlement).
struct FailingSink {
    inner: InMemorySink,
    fail_call: usize,
    calls: std::sync::atomic::AtomicUsize,
}

impl FailingSink {
    fn failing_call(fail_call: usize) -> Self {
        Self {
            inner: InMemorySink::new(),
            fail_call,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl EventSink for FailingSink {
    fn append_lines(
        &self,
        session: SessionId,
        lines: &[String],
    ) -> Result<(), prax_sessions::core::SessionError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if call == self.fail_call {
            return Err(prax_sessions::core::SessionError::Persistence {
                detail: "injected transient append failure".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(
        &self,
        session: SessionId,
    ) -> Result<Vec<String>, prax_sessions::core::SessionError> {
        self.inner.load_lines(session)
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

/// RED (pc2-rewind): a write's ledger intent must carry the file's
/// BEFORE-state, so `builtin/rewind` can restore it. A prior file
/// snapshots its content; a first write to a NEW file snapshots its
/// absence (`inline: None`), not an empty file.
#[test]
fn write_captures_a_before_snapshot_in_the_intent() {
    use prax_contract::session::FileSnapshot;
    // planted_root: the seed file needs the directory first.
    let root = planted_root("snapshot-write");
    std::fs::write(root.as_path().join("seed.txt"), "before content").expect("seed file");
    let seeded = rig();
    let outcome = call(
        &write_of(&root, &seeded),
        &seeded,
        &serde_json::json!({ "path": "seed.txt", "content": "after content" }),
    );
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "the write succeeded, got {outcome:?}"
    );
    let intents: Vec<Option<FileSnapshot>> = operation_events(&seeded)
        .into_iter()
        .filter_map(|event| match event {
            OperationEvent::Intent { before, .. } => Some(before),
            _ => None,
        })
        .collect();
    assert_eq!(intents.len(), 1, "one write, one intent: {intents:?}");
    assert_eq!(
        intents[0],
        Some(FileSnapshot {
            path: "seed.txt".to_owned(),
            inline: Some("before content".to_owned()),
            truncated: false,
        }),
        "the intent carries the file's prior content verbatim"
    );

    // A first write to a file that did NOT exist records the absence.
    let fresh = rig();
    let outcome = call(
        &write_of(&root, &fresh),
        &fresh,
        &serde_json::json!({ "path": "fresh.txt", "content": "first" }),
    );
    assert!(matches!(outcome, ToolOutcome::Succeeded { .. }));
    let intents: Vec<Option<FileSnapshot>> = operation_events(&fresh)
        .into_iter()
        .filter_map(|event| match event {
            OperationEvent::Intent { before, .. } => Some(before),
            _ => None,
        })
        .collect();
    assert_eq!(
        intents[0],
        Some(FileSnapshot {
            path: "fresh.txt".to_owned(),
            inline: None,
            truncated: false,
        }),
        "an absent prior file snapshots as None, never as empty content"
    );
}

/// RED-TEAM: the ledger intent attributed write (and edit) effects to
/// `(AgentId(session.0), session)` — a FABRICATED agent equal to the
/// session — instead of the real caller. The intent must carry the
/// calling agent from `ToolContext`, so the audit trail attributes the
/// effect to whoever drove it.
#[test]
fn write_intents_attribute_the_effect_to_the_calling_agent() {
    let root = temp_root("actor-write");
    let rig = rig();
    let agent = prax_contract::session::AgentId(uuid::Uuid::new_v4());
    let outcome = write_of(&root, &rig)
        .invoke_with_session(
            &ToolContext {
                session: SessionId(rig.session.0),
                agent: agent.clone(),
                cancellation: prax_contract::tool::CancellationToken::new(),
            },
            &serde_json::json!({ "path": "a.txt", "content": "hello" }),
        )
        .expect("write handles session-aware calls");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "the write landed"
    );
    let ops = operation_events(&rig);
    let OperationEvent::Intent { parent, .. } = &ops[0] else {
        panic!("first ledger event is the intent, got {:?}", ops[0]);
    };
    assert_eq!(
        parent.0, agent,
        "the intent names the REAL calling agent, not the session"
    );
    assert_eq!(
        parent.1, rig.session,
        "the intent names the session the effect settles through"
    );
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

/// RED (barrier-sync repro): two same-path writes in one batch used to
/// run on parallel executor threads; each rename is individually
/// atomic (unique tmp names), but the RENAME order and the ledger
/// SETTLE order could invert — the ledger's last settled write then
/// named bytes no longer on disk, and one Succeeded receipt described
/// data the other call had already clobbered. Write now declares
/// `Scheduling::Exclusive` (the executor barrier serializes within a
/// batch) AND holds a per-`WorkspaceRoot` write lock (the same-path
/// serialization across batches), so disk order == ledger order and
/// exactly one winner agrees with the ledger.
#[test]
fn parallel_same_path_writes_serialize_exactly_one_winner_with_consistent_ledger() {
    // MANY concurrent same-path writers: on the pre-fix code the last
    // thread to RENAME is rarely the last to SETTLE, so one round
    // already exposes the inversion; the fix makes the two orders
    // identical by construction.
    const WRITERS: usize = 8;
    const ROUNDS: usize = 50;
    let root = planted_root("parallel-writes");
    let rig = rig();
    // ONE tool instance (and one shared `WorkspaceRoot`), exactly what
    // the registry hands every call of a batch.
    let write = Arc::new(write_of(&root, &rig));
    // Distinct lengths, so the receipt's byte evidence identifies the
    // winner independently of the payload hash.
    let payloads: Vec<String> = (1..=WRITERS).map(|length| "x".repeat(length)).collect();

    for _ in 0..ROUNDS {
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS));
        let handles: Vec<_> = payloads
            .iter()
            .map(|content| {
                let write = Arc::clone(&write);
                let barrier = Arc::clone(&barrier);
                let session = rig.session.clone();
                let content = content.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    write
                        .invoke_with_session(
                            &ctx(&session),
                            &serde_json::json!({ "path": "same.txt", "content": content }),
                        )
                        .expect("write handles session-aware calls")
                })
            })
            .collect();
        for handle in handles {
            let outcome = handle.join().expect("writer thread does not panic");
            assert!(
                matches!(outcome, ToolOutcome::Succeeded { .. }),
                "every same-path write settles succeeded: {outcome:?}"
            );
        }

        // The file holds exactly ONE complete payload — never torn bytes.
        let on_disk = std::fs::read_to_string(root.as_path().join("same.txt"))
            .expect("the winner is readable");
        assert!(
            payloads.contains(&on_disk),
            "exactly one complete payload lands: {on_disk:?}"
        );

        // The ledger agrees with disk: the LAST settled write bound the
        // payload actually there (its intent hash and its byte count).
        let ops = operation_events(&rig);
        let last_settled = ops
            .iter()
            .filter_map(|event| match event {
                OperationEvent::Settled { operation, status } => {
                    Some((operation.clone(), status.clone()))
                }
                _ => None,
            })
            .next_back()
            .expect("both writes settled");
        let intent_hash = ops
            .iter()
            .find_map(|event| match event {
                OperationEvent::Intent {
                    operation,
                    input_hash,
                    ..
                } if operation.0 == last_settled.0.0 => Some(input_hash.clone()),
                _ => None,
            })
            .expect("the settled write has an intent");
        assert_eq!(
            intent_hash,
            fnv1a64_hex(&format!("same.txt\0{on_disk}")),
            "the last settled write is the write whose bytes are on disk"
        );
        let EffectStatus::Succeeded { receipt } = &last_settled.1 else {
            panic!("a landed write settles succeeded: {:?}", last_settled.1);
        };
        assert_eq!(
            receipt.evidence,
            serde_json::json!({ "bytes": on_disk.len() }),
            "the receipt's byte count matches the bytes on disk"
        );
    }
}

/// RED: `""`, `"."`, and `"sub/.."` all normalize ONTO the workspace
/// root, and the write used to `create_dir_all` the parent and rename a
/// plain file onto the root — converting a not-yet-existing workspace
/// root into a FILE and bricking every later call. The root itself is
/// refused before the ledger transaction opens, so nothing mutates and
/// nothing is recorded, and the workspace stays usable.
#[test]
fn write_refuses_to_overwrite_the_workspace_root() {
    let root = temp_root("root-brick"); // deliberately never created as a dir
    let rig = rig();
    for evil in ["", ".", "sub/.."] {
        let outcome = call(
            &write_of(&root, &rig),
            &rig,
            &serde_json::json!({ "path": evil, "content": "bricks the workspace" }),
        );
        match &outcome {
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                content,
            } => {
                let text = match content.first() {
                    Some(ContentBlock::Text { text }) => text,
                    other => panic!("no diagnostic text, got {other:?}"),
                };
                assert!(
                    text.contains("refusing to write the workspace root"),
                    "names the refused target: {text}"
                );
            }
            other => panic!("writing {evil:?} onto the root must refuse, got {other:?}"),
        }
        assert!(
            !root.as_path().exists(),
            "the workspace root is never converted into a file ({evil:?})"
        );
    }
    assert!(
        operation_events(&rig).is_empty(),
        "a refusal before the effect opens no ledger transaction"
    );
    call(
        &write_of(&root, &rig),
        &rig,
        &serde_json::json!({ "path": "real.txt", "content": "fine" }),
    );
    assert!(
        root.as_path().join("real.txt").exists(),
        "the workspace stayed usable after the refused calls"
    );
}

/// RED: the dispatch marker could not be recorded, yet the outcome was
/// `UnknownEffect` — "dispatch may have happened" — for an effect that
/// provably never dispatched (write dispatches strictly after the
/// marker). The honest settlement is a RECORDED Failed(Internal) that
/// says nothing was executed, mirroring run.rs's open-refusal.
#[test]
fn write_dispatch_marker_failure_settles_failed_not_unknown() {
    // Appends: 1 = session header, 2 = intent, 3 = DISPATCHED (fails),
    // 4 = the failed settlement (a transient backend, so it lands).
    let sink = Arc::new(FailingSink::failing_call(3));
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let session = sessions
        .create(None, prax_sessions::core::now_millis())
        .expect("session")
        .id();
    let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions)));
    let root = temp_root("dispatch-marker");
    let outcome = WriteTool::new(
        root.clone(),
        allow_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&sessions))),
        Arc::clone(&checkpoint),
    )
    .invoke_with_session(
        &ctx(&session),
        &serde_json::json!({ "path": "a.txt", "content": "x" }),
    )
    .expect("write handles session-aware calls");
    match &outcome {
        ToolOutcome::UnknownEffect { .. } => panic!(
            "the marker failed BEFORE dispatch — UnknownEffect contradicts \
             the contract, got {outcome:?}"
        ),
        ToolOutcome::Failed {
            error: Error::Internal { .. },
            content,
        } => {
            let text = match content.first() {
                Some(ContentBlock::Text { text }) => text,
                other => panic!("no diagnostic text, got {other:?}"),
            };
            assert!(
                text.contains("nothing was executed"),
                "states that nothing ran: {text}"
            );
        }
        other => panic!("expected a failed settlement, got {other:?}"),
    }
    assert!(
        !root.as_path().join("a.txt").exists(),
        "the effect never ran"
    );
    let settled = sessions
        .open(&session)
        .expect("session opens")
        .events(None)
        .into_iter()
        .filter_map(|event| match event.data {
            SessionEventData::Operation(operation) => Some(operation),
            _ => None,
        })
        .find_map(|operation| match operation {
            OperationEvent::Settled { status, .. } => Some(status),
            _ => None,
        })
        .expect("the failed settlement is recorded");
    assert!(
        matches!(
            settled,
            EffectStatus::Failed {
                error: Error::Internal { .. },
                ..
            }
        ),
        "the ledger holds Failed(Internal), got {settled:?}"
    );
}

// ---------- registration ----------

/// The three file tools register under their own names through the
/// CONTRACT registry seam, exactly as the plugin's apply registers
/// them: built directly from the public constructors, no helper.
#[test]
fn the_file_tools_register_under_their_own_names() {
    let registry = ToolRegistryService::new();
    let rig = rig();
    let root = temp_root("register");
    let policy = allow_mutations();
    let approval = Arc::new(ApprovalService::new(Arc::clone(&rig.sessions)));
    let read = ReadTool::new(root.clone());
    let write = WriteTool::new(
        root.clone(),
        Arc::clone(&policy),
        Arc::clone(&approval),
        Arc::clone(&rig.checkpoint),
    );
    let edit = EditTool::new(root, policy, approval, Arc::clone(&rig.checkpoint));
    let tools: Vec<Arc<dyn ToolImpl>> = vec![Arc::new(read), Arc::new(write), Arc::new(edit)];
    for tool in tools {
        registry.register(tool).expect("registers");
    }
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

// ---------- the model-facing descriptions stay honest ----------
//
// The write/edit definitions used to promise "runs exclusively so
// workspace file mutations never overlap" — an overclaim: the
// Exclusive scheduling serializes write/edit against EACH OTHER, but
// a shell command (`builtin/run`) can still mutate the same files
// concurrently. The schema text is the model's only view of the
// concurrency contract, so it must never promise more than the
// executor delivers.

#[test]
fn write_edit_descriptions_do_not_overclaim_serialization() {
    let rig = rig();
    let root = temp_root("schema-docs");
    let write = write_of(&root, &rig).definition();
    let edit = edit_of(&root, &rig).definition();
    for (name, definition) in [("write", write), ("edit", edit)] {
        assert!(
            !definition.description.contains("never overlap"),
            "builtin/{name} must not promise that workspace mutations \
             NEVER overlap — shell commands stay concurrent: {}",
            definition.description
        );
        assert!(
            definition
                .description
                .contains("Serialized against other builtin write/edit calls"),
            "builtin/{name} must state what the serialization DOES \
             cover — its sibling file tools: {}",
            definition.description
        );
        assert!(
            definition
                .description
                .contains("shell commands can still mutate workspace files concurrently"),
            "builtin/{name} must state what the serialization does NOT \
             cover — concurrent shell mutation: {}",
            definition.description
        );
    }
}

// ---------- the guard chain: the serve posture's human gate ----------
//
// Write and edit are persistent mutations, so the serve posture's
// policy asks; the tool rounds the ask to the attached decider through
// the ledgered chain `run` uses. Nobody to ask is a refusal — the safe
// direction — and an answer of AllowOnce is the only permit.

/// An `ask` policy and no decider: the mutation refuses closed,
/// lands nothing, and ledgered no external effect.
#[test]
fn an_ask_verdict_without_a_decider_refuses_the_write() {
    let rig = rig();
    let root = temp_root("ask-no-decider");
    let write = WriteTool::new(
        root.clone(),
        ask_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    );
    let outcome = call(
        &write,
        &rig,
        &serde_json::json!({ "path": "a.txt", "content": "x" }),
    );
    assert!(
        matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "no decider is a refusal, not a write: {outcome:?}"
    );
    assert!(!root.as_path().join("a.txt").exists(), "nothing landed");
    let effects = rig
        .sessions
        .open(&rig.session)
        .expect("open")
        .events(None)
        .into_iter()
        .filter(|event| {
            matches!(
                event.data,
                SessionEventData::Operation(_) | SessionEventData::ToolResult { .. }
            )
        })
        .count();
    assert_eq!(
        effects, 0,
        "a refused write never reached its effect ledger"
    );
}

/// The same ask answered `AllowOnce` through the bridge equivalent: the
/// exact approved payload lands.
#[test]
fn an_allowonce_answer_lets_the_write_run() {
    let rig = rig();
    let root = temp_root("ask-allowed");
    let write = WriteTool::new(
        root.clone(),
        ask_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    );
    write.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let outcome = call(
        &write,
        &rig,
        &serde_json::json!({ "path": "a.txt", "content": "human-ok" }),
    );
    assert!(
        matches!(&outcome, ToolOutcome::Succeeded { .. }),
        "an AllowOnce answer dispatches the write: {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.as_path().join("a.txt")).expect("written"),
        "human-ok",
        "the approved payload is what landed"
    );
}

/// A rejecting human blocks the mutation exactly like nobody answering.
#[test]
fn a_reject_answer_refuses_the_write() {
    let rig = rig();
    let root = temp_root("ask-reject");
    let write = WriteTool::new(
        root.clone(),
        ask_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    );
    write.attach_decider(Arc::new(Always(ApprovalDecision::Reject)));
    let outcome = call(
        &write,
        &rig,
        &serde_json::json!({ "path": "a.txt", "content": "x" }),
    );
    assert!(
        matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "a reject blocks: {outcome:?}"
    );
    assert!(!root.as_path().join("a.txt").exists(), "nothing landed");
}

/// An `ask` policy and no decider refuse the edit closed, and an
/// `AllowOnce` answer lets the rewrite through.
#[test]
fn an_ask_verdict_gates_the_edit() {
    let rig = rig();
    let root = planted_root("ask-edit");
    std::fs::write(root.as_path().join("m.txt"), "one two\n").expect("fixture");
    let edit = EditTool::new(
        root.clone(),
        ask_mutations(),
        Arc::new(ApprovalService::new(Arc::clone(&rig.sessions))),
        Arc::clone(&rig.checkpoint),
    );
    let refused = call_edit(
        &edit,
        &rig,
        &serde_json::json!({ "path": "m.txt", "old": "one", "new": "UNO" }),
    );
    assert!(
        matches!(
            &refused,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "no decider is a refusal: {refused:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.as_path().join("m.txt")).expect("unchanged"),
        "one two\n",
        "the refused edit mutated nothing"
    );

    edit.attach_decider(Arc::new(Always(ApprovalDecision::AllowOnce)));
    let outcome = call_edit(
        &edit,
        &rig,
        &serde_json::json!({ "path": "m.txt", "old": "one", "new": "UNO" }),
    );
    assert!(
        matches!(&outcome, ToolOutcome::Succeeded { .. }),
        "the answered edit runs: {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(root.as_path().join("m.txt")).expect("rewritten"),
        "UNO two\n",
        "the approved rewrite landed"
    );
}
