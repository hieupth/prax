//! The delegation-surface mount: both delegation tools register through
//! the mount, the mount returns the manager whose interrupt seam the
//! control tools receive, and a refusing registry fails the mount
//! closed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use prax_contract::orchestration::{ChildTurnReport, ChildTurnRunner};
use prax_contract::session::broadcast;
use prax_contract::session::{
    AgentId, AssistantDelta, Projection, SessionError, SessionEvent, SessionEventData,
    SessionHandle, SessionId, SessionLog, SessionSeq, SessionStore, Timestamp, WorkflowEvent,
    now_millis,
};
use prax_contract::tool::{NamespacedName, ToolDefinition, ToolImpl, ToolOutcome};
use prax_orchestration::dag::{NodeSpec, WorkflowSpec};
use prax_orchestration::mount;
use prax_orchestration::run::WorkflowService;
use prax_sessions::core::{InMemorySink, SessionCore};
use prax_tools::registry::ToolRegistryService;

/// A scripted child-turn seam: the mount never calls it during
/// registration, it only needs the trait object to exist.
struct ScriptedRunner;

impl ChildTurnRunner for ScriptedRunner {
    fn run_child_turn(
        &self,
        _agent: prax_contract::session::AgentId,
        _session: &SessionId,
        _task: &str,
        _limits: prax_contract::orchestration::ChildTurnLimits,
    ) -> Result<ChildTurnReport, String> {
        Ok(ChildTurnReport {
            final_text: "scripted".to_owned(),
            hit_step_limit: false,
        })
    }
}

#[tokio::test]
async fn the_mount_registers_task_and_workflow_and_returns_the_manager() {
    let registry: Arc<dyn prax_contract::tool::ToolRegistry> = Arc::new(ToolRegistryService::new());
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let manager = mount(
        registry.as_ref(),
        Arc::clone(&sessions),
        Arc::new(ScriptedRunner),
        None,
    )
    .expect("the mount registers both delegation tools");

    let names: Vec<String> = registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"tool-subagent/task".to_owned()),
        "the registry snapshot advertises `task`: {names:?}"
    );
    assert!(
        names.contains(&"tool-workflow/workflow".to_owned()),
        "the registry snapshot advertises `workflow`: {names:?}"
    );
    // The manager comes back so the control tools can receive its
    // interrupt seam without naming this crate.
    let _ = manager;
}

/// Holds the `tool-subagent/task` name so the mount's first
/// registration is refused.
struct Squatter;

impl ToolImpl for Squatter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            NamespacedName {
                namespace: "tool-subagent".to_owned(),
                name: "task".to_owned(),
            },
            "squatter",
            serde_json::json!({ "type": "object" }),
        )
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        unreachable!("the squatter is never invoked")
    }
}

#[tokio::test]
async fn a_refusing_registry_fails_the_mount() {
    // A squatter already holds `tool-subagent/task`; the registry
    // refuses the first registration and the mount must fail closed —
    // the workflow tool never mounts behind a half-mounted task tool.
    let registry = Arc::new(ToolRegistryService::new());
    registry
        .register(Arc::new(Squatter))
        .expect("the squatter takes the name first");
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));

    let error = mount(registry.as_ref(), sessions, Arc::new(ScriptedRunner), None)
        .expect_err("a refusing registry must fail the mount");
    assert!(
        error.to_string().contains("orchestration mount failed"),
        "the registration conflict surfaces as a mount error: {error}"
    );
    let names: Vec<String> = registry
        .snapshot()
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        !names.contains(&"tool-workflow/workflow".to_owned()),
        "the workflow tool must not mount behind the refusal: {names:?}"
    );
}

// ---------- the seam: a store that is not the session crate's ----------

type Logs = Arc<Mutex<BTreeMap<uuid::Uuid, Arc<FakeLog>>>>;

/// A second session store — an in-memory ledger that is NOT a
/// `SessionCore`. It proves the delegation surface rides the CONTRACT
/// store trait, never the session crate's concrete core.
struct FakeStore {
    logs: Logs,
}

struct FakeLog {
    id: SessionId,
    events: Mutex<Vec<SessionEvent>>,
    live: broadcast::Sender<SessionEvent>,
    transient: broadcast::Sender<AssistantDelta>,
}

impl FakeStore {
    fn new() -> (Arc<Self>, Logs) {
        let logs = Arc::new(Mutex::new(BTreeMap::new()));
        (
            Arc::new(Self {
                logs: Arc::clone(&logs),
            }),
            logs,
        )
    }

    fn insert(&self, id: &SessionId) -> SessionHandle {
        let log = Arc::new(FakeLog {
            id: id.clone(),
            events: Mutex::new(Vec::new()),
            live: broadcast::channel(16).0,
            transient: broadcast::channel(16).0,
        });
        self.logs
            .lock()
            .expect("fake store lock")
            .insert(id.0, Arc::clone(&log));
        let log: Arc<dyn SessionLog> = log;
        SessionHandle::new(log)
    }
}

impl SessionStore for FakeStore {
    fn create(
        &self,
        _parent: Option<SessionId>,
        _now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        Ok(self.insert(&SessionId(uuid::Uuid::new_v4())))
    }

    fn create_with_id(
        &self,
        id: SessionId,
        _parent: Option<SessionId>,
        _now: Timestamp,
    ) -> Result<SessionHandle, SessionError> {
        if self
            .logs
            .lock()
            .expect("fake store lock")
            .contains_key(&id.0)
        {
            return Err(SessionError::Persistence {
                detail: format!("session {} already exists", id.0),
            });
        }
        Ok(self.insert(&id))
    }

    fn open(&self, id: &SessionId) -> Result<SessionHandle, SessionError> {
        self.logs
            .lock()
            .expect("fake store lock")
            .get(&id.0)
            .cloned()
            .map(|log| {
                let log: Arc<dyn SessionLog> = log;
                SessionHandle::new(log)
            })
            .ok_or(SessionError::UnknownSession)
    }
}

impl SessionLog for FakeLog {
    fn id(&self) -> SessionId {
        self.id.clone()
    }

    fn append(
        &self,
        batch: Vec<SessionEventData>,
        now: Timestamp,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let mut events = self.events.lock().expect("fake log lock");
        let base = u64::try_from(events.len()).expect("event count fits u64");
        let committed: Vec<SessionEvent> = batch
            .into_iter()
            .enumerate()
            .map(|(index, data)| SessionEvent {
                seq: SessionSeq(base + u64::try_from(index).expect("index fits u64")),
                time: now,
                data,
            })
            .collect();
        events.extend(committed.iter().cloned());
        for event in &committed {
            let _ = self.live.send(event.clone());
        }
        Ok(committed)
    }

    fn events(&self, from: Option<SessionSeq>) -> Vec<SessionEvent> {
        let events = self.events.lock().expect("fake log lock");
        match from {
            Some(from) => events
                .iter()
                .filter(|event| event.seq >= from)
                .cloned()
                .collect(),
            None => events.clone(),
        }
    }

    fn projection(&self) -> Projection {
        Projection::default()
    }

    fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.live.subscribe()
    }

    fn subscribe_transient(&self) -> broadcast::Receiver<AssistantDelta> {
        self.transient.subscribe()
    }

    fn publish_transient(&self, delta: AssistantDelta) {
        let _ = self.transient.send(delta);
    }

    fn is_settled(&self, _operation: &prax_contract::session::OperationId) -> bool {
        false
    }
}

#[tokio::test]
async fn the_mount_boots_over_a_foreign_session_store() {
    let registry: Arc<dyn prax_contract::tool::ToolRegistry> = Arc::new(ToolRegistryService::new());
    let (fake, logs) = FakeStore::new();
    let store: Arc<dyn SessionStore> = fake;

    mount(
        registry.as_ref(),
        Arc::clone(&store),
        Arc::new(ScriptedRunner),
        None,
    )
    .expect("the mount boots over a store that is not the session crate's");

    // The seam is live end to end: a run opened through the workflow
    // service lands in the FOREIGN store's ledger.
    let parent = store
        .create(None, now_millis())
        .expect("the foreign store mints a session")
        .id();
    let spec = WorkflowSpec {
        nodes: vec![NodeSpec {
            id: "a".to_owned(),
            task: "first".to_owned(),
            depends_on: Vec::new(),
        }],
    };
    let run = WorkflowService::new(Arc::clone(&store))
        .open(&AgentId(uuid::Uuid::new_v4()), &parent, &spec)
        .expect("opens a run through the seam");
    let logs = logs.lock().expect("fake store lock");
    let events = logs
        .get(&parent.0)
        .expect("the parent has a fake log")
        .events
        .lock()
        .expect("fake log lock");
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            SessionEventData::Workflow(WorkflowEvent::Started { run: started, .. }) if started.0 == run.run.0
        )),
        "the run's `workflow/started` landed through the seam: {:?}",
        events.iter().map(|event| &event.data).collect::<Vec<_>>()
    );
}
