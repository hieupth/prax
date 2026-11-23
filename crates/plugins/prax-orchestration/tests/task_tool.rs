//! The `task` tool: delegation through the manager, correlation exact.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use prax_contract::error::Error;
use prax_contract::orchestration::SubagentStop;
use prax_contract::session::{AgentId, SessionEventData, SessionId, SessionStore, SubagentEvent};
use prax_contract::tool::ToolImpl;
use prax_contract::tool::{ToolContext, ToolOutcome};
use prax_orchestration::manager::{Budget, ChildOutcome, SubagentManagerService};
use prax_orchestration::subagents::ChildExecutor;
use prax_sessions::core::{EventSink, InMemorySink, SessionCore, SessionError, now_millis};

struct ScriptedChild {
    output: &'static str,
}

impl ChildExecutor for ScriptedChild {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        ChildOutcome {
            activation: job.activation,
            stop: SubagentStop::Completed,
            output: self.output.to_owned(),
        }
    }
}

fn rig(
    output: &'static str,
) -> (
    prax_orchestration::task_tool::TaskTool,
    Arc<dyn SessionStore>,
    SessionId,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let tool = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(ScriptedChild { output }),
        0,
        Budget::default(),
    );
    (tool, sessions, session)
}

/// The executor's per-call context for a direct tool call in these
/// tests: the given session under the given agent and a fresh token.
fn ctx_for(session: &SessionId, agent: &AgentId) -> ToolContext {
    ToolContext {
        session: SessionId(session.0),
        agent: AgentId(agent.0),
        cancellation: prax_contract::tool::CancellationToken::new(),
    }
}

#[test]
fn task_returns_the_child_output_and_ledgers_lineage() {
    let (tool, sessions, session) = rig("the analysis is done");
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "analyze the dataset" }),
        )
        .expect("tool settles");
    let ToolOutcome::Succeeded { content, .. } = &outcome else {
        panic!("expected success, got {outcome:?}");
    };
    assert!(
        format!("{content:?}").contains("the analysis is done"),
        "child output flows back"
    );
    let events = sessions.open(&session).expect("opens").events(None);
    let tags: Vec<String> = events
        .iter()
        .map(|event| prax_contract::wire::tag_of(&event.data))
        .collect();
    assert_eq!(
        tags,
        vec![
            "subagent/activated".to_owned(),
            "subagent/settled".to_owned()
        ],
        "ledger: {tags:?}"
    );
}

#[test]
fn task_at_max_depth_fails_honestly() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let tool = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(ScriptedChild { output: "never" }),
        prax_orchestration::manager::max_depth(),
        Budget::default(),
    );
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "go deeper" }),
        )
        .expect("tool settles with a failure");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Conflict { .. },
                ..
            }
        ),
        "the depth ceiling is contention with committed policy, not malformed \
         input: {outcome:?}"
    );
    assert!(
        model_text_of(&outcome).contains("depth ceiling"),
        "the ceiling's reason reaches the model: {outcome:?}"
    );
}

/// The durable delegation event must attribute to the REAL parent agent
/// from the call context: a fresh random id per call orphaned the
/// lineage (and silently defeated the manager's per-parent concurrency
/// cap, since no two calls ever shared a parent).
#[test]
fn task_delegation_ledger_records_the_real_parent_agent() {
    let (tool, sessions, session) = rig("child work");
    let parent = AgentId(uuid::Uuid::new_v4());
    let ctx = ctx_for(&session, &parent);
    for prompt in ["first delegation", "second delegation"] {
        let outcome = tool
            .invoke_with_session(&ctx, &serde_json::json!({ "prompt": prompt }))
            .expect("tool settles");
        assert!(
            matches!(outcome, ToolOutcome::Succeeded { .. }),
            "delegation runs: {outcome:?}"
        );
    }
    let events = sessions.open(&session).expect("opens").events(None);
    let parents: Vec<AgentId> = events
        .iter()
        .filter_map(|event| match &event.data {
            SessionEventData::Subagent(SubagentEvent::Activated { parent, .. }) => {
                Some(AgentId(parent.0))
            }
            _ => None,
        })
        .collect();
    assert_eq!(parents.len(), 2, "two delegations, two activations");
    assert!(
        parents.iter().all(|recorded| recorded == &parent),
        "every ledger event records the REAL parent {parent:?}, got {parents:?}"
    );
}

// ---------------------------------------------------------------------------
// The child ceiling (contract §6): children never get more than their
// parent — the child turn is admitted only under the ceiling the policy
// intersects from the parent's and the child's own decisions.
// ---------------------------------------------------------------------------

/// A ceiling seam that refuses every delegation at the seam itself.
struct DenyCeiling;

impl prax_contract::tool::ChildCeiling for DenyCeiling {
    fn ceiling(
        &self,
        _tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        prax_contract::tool::GateVerdict::Deny {
            reason: "the ceiling refuses".to_owned(),
        }
    }
}

/// A ceiling seam that allows every delegation (the positive control).
struct AllowCeiling;

impl prax_contract::tool::ChildCeiling for AllowCeiling {
    fn ceiling(
        &self,
        _tool: &prax_contract::tool::NamespacedName,
    ) -> prax_contract::tool::GateVerdict {
        prax_contract::tool::GateVerdict::Allow
    }
}

/// A child executor that must NEVER run: the ceiling refusal has to
/// happen before the manager admits anything.
struct NeverRuns;

impl ChildExecutor for NeverRuns {
    fn run(&self, job: prax_orchestration::manager::ActivationJob) -> ChildOutcome {
        unreachable!(
            "a denied delegation must never admit a child: {:?}",
            job.activation
        )
    }
}

/// The delegation goes THROUGH the ceiling: a denying seam refuses the
/// admission (no ledger event, no child run), an allowing seam admits
/// the child normally.
#[test]
fn child_delegation_goes_through_policy_ceiling() {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::clone(&sessions)));
    let denied = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(NeverRuns),
        0,
        Budget::default(),
    )
    .with_ceiling(Arc::new(DenyCeiling));
    let outcome = denied
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "go" }),
        )
        .expect("tool settles");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Forbidden { .. },
                ..
            }
        ),
        "a denied ceiling refuses the delegation: {outcome:?}"
    );
    assert!(
        model_text_of(&outcome).contains("the ceiling refuses"),
        "the policy's reason reaches the model: {outcome:?}"
    );
    assert!(
        sessions
            .open(&session)
            .expect("opens")
            .events(None)
            .is_empty(),
        "the refused delegation ledgered nothing"
    );

    // Positive control: the same rig under an allowing ceiling admits
    // the child and settles normally.
    let allowed = prax_orchestration::task_tool::TaskTool::new(
        Arc::clone(&manager),
        Arc::new(ScriptedChild {
            output: "child work",
        }),
        0,
        Budget::default(),
    )
    .with_ceiling(Arc::new(AllowCeiling));
    let outcome = allowed
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "go" }),
        )
        .expect("tool settles");
    assert!(
        matches!(outcome, ToolOutcome::Succeeded { .. }),
        "an allowing ceiling admits the child: {outcome:?}"
    );
}

fn model_text_of(outcome: &ToolOutcome) -> String {
    let content = match outcome {
        ToolOutcome::Succeeded { content, .. } | ToolOutcome::Failed { content, .. } => content,
        other => panic!("expected a settled outcome, got {other:?}"),
    };
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A sink that refuses the next append, to force the manager's ledger
/// write to fail (same rig as the manager's phantom-reservation test).
struct RefusingOnceSink {
    inner: InMemorySink,
    refuse: AtomicBool,
}

impl EventSink for RefusingOnceSink {
    fn append_lines(&self, session: SessionId, lines: &[String]) -> Result<(), SessionError> {
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(SessionError::Persistence {
                detail: "forced refusal".to_owned(),
            });
        }
        self.inner.append_lines(session, lines)
    }

    fn load_lines(&self, session: SessionId) -> Result<Vec<String>, SessionError> {
        self.inner.load_lines(session)
    }
}

/// A refused ledger append is OUR breakage, not the caller's: the
/// arguments were fine — the store refused the write. Settling it as
/// `InvalidInput` told the model its prompt was malformed, so it would
/// rewrite the very arguments that were never the problem.
#[test]
fn task_persistence_failure_is_not_invalid_input() {
    let sink = Arc::new(RefusingOnceSink {
        inner: InMemorySink::new(),
        refuse: AtomicBool::new(false),
    });
    let durable: Arc<RefusingOnceSink> = Arc::clone(&sink);
    let sessions = SessionCore::new(durable);
    let session = sessions.create(None, now_millis()).expect("session").id();
    let manager = Arc::new(SubagentManagerService::new(Arc::new(sessions)));
    let tool = prax_orchestration::task_tool::TaskTool::new(
        manager,
        Arc::new(ScriptedChild { output: "x" }),
        0,
        Budget::default(),
    );
    sink.refuse.store(true, Ordering::SeqCst);
    let outcome = tool
        .invoke_with_session(
            &ctx_for(&session, &AgentId(uuid::Uuid::new_v4())),
            &serde_json::json!({ "prompt": "analyze the dataset" }),
        )
        .expect("tool settles");
    assert!(
        matches!(
            outcome,
            ToolOutcome::Failed {
                error: Error::Internal { .. },
                ..
            }
        ),
        "a refused ledger append is an Internal failure, not bad input: \
         {outcome:?}"
    );
    assert!(
        model_text_of(&outcome).contains("persistence failed"),
        "the store's reason still reaches the model: {outcome:?}"
    );
}
