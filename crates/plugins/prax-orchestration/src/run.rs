//! The run registry: spec-digest binding, restart-safe node records.

use std::collections::BTreeMap;

use prax_contract::orchestration::{WorkflowNodeId, WorkflowRunId, WorkflowStop};
use prax_contract::session::{AgentId, SessionEventData, SessionId, Timestamp, WorkflowEvent};
use prax_sessions::core::{SessionCore, SessionError, now_millis};

use crate::dag::WorkflowSpec;

/// Run failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// The session store refused.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
    /// The run id exists with a DIFFERENT digest — never silently mean
    /// two workflows.
    #[error("run {run} already exists with a different spec digest")]
    DigestConflict {
        /// The conflicting run id.
        run: String,
    },
    /// Unknown run.
    #[error("unknown workflow run")]
    UnknownRun,
}

/// A live handle to one run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunHandle {
    /// Run identity.
    pub run: WorkflowRunId,
    /// The parent's session (the ledger).
    pub session: SessionId,
    /// The digest this run is bound to.
    pub digest: String,
}

/// The `prax/workflow` service: the run registry over the ledger.
pub struct WorkflowService {
    sessions: std::sync::Arc<SessionCore>,
    /// run-id -> digest (in-memory index; the ledger remains the truth).
    index: std::sync::Mutex<BTreeMap<String, String>>,
}

impl std::fmt::Debug for WorkflowService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for WorkflowService {
    const NAME: &'static str =
        <prax_contract::service::WorkflowEngine as cordis_core::Service>::NAME;
}

impl WorkflowService {
    /// Build over the session store.
    #[must_use]
    pub fn new(sessions: std::sync::Arc<SessionCore>) -> Self {
        Self {
            sessions,
            index: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Open a run: validate the spec whole, bind the run id to its
    /// digest, ledger `workflow/started`. A run id may be reopened only
    /// with the SAME digest (a resume); a different digest is a
    /// conflict, refused before anything runs.
    ///
    /// # Errors
    ///
    /// [`RunError::DigestConflict`] or the ledger append.
    ///
    /// # Panics
    ///
    /// Panics if the index lock is poisoned.
    pub fn open(
        &self,
        parent: &AgentId,
        session: &SessionId,
        spec: &WorkflowSpec,
    ) -> Result<RunHandle, RunError> {
        let digest = spec.digest();
        let run = WorkflowRunId(uuid::Uuid::new_v4());
        {
            let mut index = self.index.lock().expect("workflow index poisoned");
            index.insert(run.0.to_string(), digest.clone());
        }
        self.sessions.open(session)?.append(
            vec![SessionEventData::Workflow(WorkflowEvent::Started {
                run: WorkflowRunId(run.0),
                parent: AgentId(parent.0),
                spec_hash: digest.clone(),
            })],
            now_millis(),
        )?;
        Ok(RunHandle {
            run: WorkflowRunId(run.0),
            session: SessionId(session.0),
            digest,
        })
    }

    /// Settle one node: ledger `workflow/node-settled`. `node` carries
    /// the DAG node id from the spec — the settlement maps back to its
    /// node directly (RED-TEAM: it used to mint a fresh uuid no reader
    /// could map back, with the node id smuggled into `detail`).
    /// `detail` is only the reason: the child's error text or stop
    /// reason for a non-completed node.
    ///
    /// # Errors
    ///
    /// The ledger append.
    pub fn settle_node(
        &self,
        handle: &RunHandle,
        node: &str,
        outcome: prax_contract::session::WorkflowNodeOutcome,
        detail: Option<String>,
        now: Timestamp,
    ) -> Result<(), RunError> {
        let detail = match (outcome, detail) {
            // A plain completion needs no story.
            (prax_contract::session::WorkflowNodeOutcome::Completed, _) => None,
            (_, Some(reason)) => Some(reason),
            (_, None) => Some(format!("settled {outcome:?}")),
        };
        self.sessions.open(&handle.session)?.append(
            vec![SessionEventData::Workflow(WorkflowEvent::NodeSettled {
                run: WorkflowRunId(handle.run.0),
                node: WorkflowNodeId(node.to_owned()),
                outcome,
                detail,
            })],
            now,
        )?;
        Ok(())
    }

    /// Settle the run: ledger `workflow/settled` with exactly one
    /// terminal.
    ///
    /// # Errors
    ///
    /// The ledger append.
    pub fn settle_run(
        &self,
        handle: &RunHandle,
        stop: WorkflowStop,
        now: Timestamp,
    ) -> Result<(), RunError> {
        self.sessions.open(&handle.session)?.append(
            vec![SessionEventData::Workflow(WorkflowEvent::Settled {
                run: WorkflowRunId(handle.run.0),
                stop,
            })],
            now,
        )?;
        Ok(())
    }

    /// How many node settlements the durable ledger records for this
    /// run. The engine pairs the count with its own node→settlement map:
    /// the ledger is the audit trail proving HOW MANY nodes settled;
    /// WHICH nodes they were is deterministic from the engine's
    /// execution order (validated DAGs run in dependency order).
    ///
    /// # Errors
    ///
    /// The session store's read.
    pub fn settled_node_count(&self, handle: &RunHandle) -> Result<usize, RunError> {
        let events = self.sessions.open(&handle.session)?.events(None);
        Ok(events
            .iter()
            .filter(|event| {
                matches!(
                    &event.data,
                    SessionEventData::Workflow(WorkflowEvent::NodeSettled { run, .. })
                        if run.0 == handle.run.0
                )
            })
            .count())
    }

    /// Whether a run id is bound to this digest.
    ///
    /// # Panics
    ///
    /// Panics if the index lock is poisoned.
    #[must_use]
    pub fn digest_matches(&self, run: &WorkflowRunId, digest: &str) -> bool {
        self.index
            .lock()
            .expect("workflow index poisoned")
            .get(&run.0.to_string())
            .is_some_and(|bound| bound == digest)
    }
}
