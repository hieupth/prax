//! The run registry: spec-digest binding, restart-safe node records.

use std::collections::BTreeSet;

use prax_contract::orchestration::{WorkflowNodeId, WorkflowRunId, WorkflowStop};
use prax_contract::session::{
    AgentId, SessionError, SessionEventData, SessionId, SessionStore, Timestamp, WorkflowEvent,
    now_millis,
};

use crate::dag::WorkflowSpec;

/// Run failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// The session store refused.
    #[error("session store: {0}")]
    Session(#[from] SessionError),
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
}

/// The `prax/workflow` service: the run registry over the ledger.
pub struct WorkflowService {
    sessions: std::sync::Arc<dyn SessionStore>,
}

impl std::fmt::Debug for WorkflowService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for WorkflowService {
    // The catalogue marker this name used to borrow was removed with
    // the `workflow-engine-linux` realm; the service keeps its
    // rendezvous name as a literal.
    const NAME: &'static str = "prax/workflow-engine";
}

impl WorkflowService {
    /// Build over the session store.
    #[must_use]
    pub fn new(sessions: std::sync::Arc<dyn SessionStore>) -> Self {
        Self { sessions }
    }

    /// Open a run: validate the spec whole, bind the run id to its
    /// digest, ledger `workflow/started`. A resume binds the SAME
    /// digest against the ledger's `workflow/started`
    /// ([`WorkflowService::resume_state`]); a different digest is a
    /// conflict, refused before anything runs.
    ///
    /// # Errors
    ///
    /// The ledger append.
    pub fn open(
        &self,
        parent: &AgentId,
        session: &SessionId,
        spec: &WorkflowSpec,
    ) -> Result<RunHandle, RunError> {
        let digest = spec.digest();
        let run = WorkflowRunId(uuid::Uuid::new_v4());
        self.sessions.open(session)?.append(
            vec![SessionEventData::Workflow(WorkflowEvent::Started {
                run: WorkflowRunId(run.0),
                parent: AgentId(parent.0),
                spec_hash: digest,
            })],
            now_millis(),
        )?;
        Ok(RunHandle {
            run: WorkflowRunId(run.0),
            session: SessionId(session.0),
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

    /// What the durable ledger records about one run, read for a
    /// resume: the spec digest the run started with, the node ids whose
    /// settlements the ledger proves `Completed`, and the recorded
    /// terminal, if `workflow/settled` already landed. These real node
    /// ids — not a settlement count, not a schedule replay — are the
    /// resume input, and they survive the crash that interrupted the
    /// run.
    ///
    /// # Errors
    ///
    /// [`RunError::UnknownRun`] when the ledger has no `workflow/started`
    /// for this run id, or the session store's read fails.
    pub fn resume_state(&self, handle: &RunHandle) -> Result<ResumeState, RunError> {
        let events = self.sessions.open(&handle.session)?.events(None);
        let mut state = ResumeState {
            spec_hash: String::new(),
            settled: BTreeSet::new(),
            terminal: None,
        };
        let mut started = false;
        for event in &events {
            match &event.data {
                SessionEventData::Workflow(WorkflowEvent::Started { run, spec_hash, .. })
                    if run.0 == handle.run.0 =>
                {
                    state.spec_hash.clone_from(spec_hash);
                    started = true;
                }
                SessionEventData::Workflow(WorkflowEvent::NodeSettled {
                    run,
                    node,
                    outcome: prax_contract::session::WorkflowNodeOutcome::Completed,
                    ..
                }) if run.0 == handle.run.0 => {
                    state.settled.insert(node.0.clone());
                }
                SessionEventData::Workflow(WorkflowEvent::Settled { run, stop })
                    if run.0 == handle.run.0 =>
                {
                    state.terminal = Some(*stop);
                }
                _ => {}
            }
        }
        if !started {
            return Err(RunError::UnknownRun);
        }
        Ok(state)
    }
}

/// The ledger's durable picture of one run, as [`WorkflowService::resume_state`]
/// reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeState {
    /// The spec digest the run started with (from `workflow/started`).
    pub spec_hash: String,
    /// DAG node ids the ledger proves settled `Completed`. Failed or
    /// cancelled settlements are not reusable — their nodes re-run.
    pub settled: BTreeSet<String>,
    /// The recorded terminal, if the run already settled.
    pub terminal: Option<WorkflowStop>,
}
