//! `builtin/task_output` — the status door for a tracked background
//! task.
//!
//! `builtin/run` with `run_in_background` starts a task through the
//! contract background-registry seam and returns its id immediately;
//! THIS tool reads the task's status and bounded output tail, and
//! stops the task's whole process group with `kill: true` (the
//! Claude-Code `TaskOutput` shape: one tool, an optional kill — not
//! two).
//! The call creates NO external effect of its own: a read only reports
//! what the registry observed, and a kill stops a process the session
//! itself started (the same authority the run's timeout already had).

use std::borrow::Cow;
use std::sync::Arc;

use prax_contract::background::{BackgroundRegistry, BackgroundTaskSnapshot, BackgroundTaskStatus};
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId};
use prax_contract::tool::{ToolContext, ToolDefinition, ToolImpl, ToolOutcome};

use crate::builtin_provenance;
use crate::invalid;
use crate::redact::Redactor;

/// The `builtin/task_output` tool over the registry seam.
pub struct TaskOutputTool {
    registry: Arc<dyn BackgroundRegistry>,
    /// The secret redactor ([`crate::redact`]) for the presented tail;
    /// `None` until mounted — an absent redactor masks nothing, so
    /// tests never redact by accident (the file-read tool's shape).
    redactor: Option<Arc<Redactor>>,
}

impl std::fmt::Debug for TaskOutputTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskOutputTool").finish_non_exhaustive()
    }
}

impl TaskOutputTool {
    /// Assemble over the background-registry seam the caller hands in.
    #[must_use]
    pub fn new(registry: Arc<dyn BackgroundRegistry>) -> Self {
        Self {
            registry,
            redactor: None,
        }
    }

    /// Mount the secret redactor whose captured values are masked from
    /// the presented tail (see [`crate::redact`]); without one the tail
    /// is presented exactly as captured.
    #[must_use]
    pub fn with_redactor(mut self, redactor: Arc<Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// One status read, or a read-then-kill. The shell key is the
    /// SESSION — the same identity `builtin/run` spawns under — so a
    /// task is visible (and killable) only to the conversation that
    /// started it; a foreign or unknown id is indistinguishable from a
    /// nonexistent one.
    fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolOutcome {
        let Some(task_id) = arguments.get("task_id").and_then(|value| value.as_str()) else {
            return invalid("task_output requires a `task_id` string");
        };
        if task_id.trim().is_empty() {
            return invalid("task_output requires a non-empty `task_id` string");
        }
        let kill = match arguments.get("kill") {
            None | Some(serde_json::Value::Null) => false,
            Some(value) => {
                let Some(flag) = value.as_bool() else {
                    return invalid(&format!(
                        "task_output: `kill` must be a boolean, got {value}"
                    ));
                };
                flag
            }
        };
        let agent = AgentId(ctx.session.0);
        let snapshot = if kill {
            self.registry.kill(&agent, task_id)
        } else {
            self.registry.snapshot(&agent, task_id)
        };
        let Some(snapshot) = snapshot else {
            return invalid(&format!("task_output: no such task `{task_id}`"));
        };
        let kill_state = if !kill {
            KillRequest::ReadOnly
        } else if snapshot.status == BackgroundTaskStatus::Killed {
            KillRequest::Stopped
        } else {
            KillRequest::FinishedFirst
        };
        present(
            &snapshot,
            kill_state,
            &ctx.session,
            self.redactor.as_deref(),
        )
    }
}

impl ToolImpl for TaskOutputTool {
    fn definition(&self) -> ToolDefinition {
        crate::task_output_definition()
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        // The registry looks tasks up by the session-keyed shell
        // identity; a session-less call could never be scoped.
        invalid(
            "task_output needs a session context (the executor's \
             session-aware path); it cannot run session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        Some(self.call(ctx, arguments))
    }
}

/// What the call's `kill` flag did: nothing (a read), stopped the
/// group, or arrived after the task had already finished — the third
/// is reported as what it was, never as a kill that never happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillRequest {
    ReadOnly,
    Stopped,
    FinishedFirst,
}

/// The agent-shaped presentation: task id and status first (what the
/// model decides from), then the bounded tail the registry captured —
/// through the secret redactor ([`crate::redact`]), so a captured
/// operator-environment or session-tracked export value that the task
/// echoed never reaches the transcript verbatim.
fn present(
    snapshot: &BackgroundTaskSnapshot,
    kill: KillRequest,
    session: &SessionId,
    redactor: Option<&Redactor>,
) -> ToolOutcome {
    use std::fmt::Write as _;
    let (status_word, exit_code) = match snapshot.status {
        BackgroundTaskStatus::Running => ("running", None),
        BackgroundTaskStatus::Completed { exit_code } => ("completed", exit_code),
        BackgroundTaskStatus::Killed => ("killed", None),
        // The status enum is non_exhaustive; a future kind reads as
        // unknown rather than masquerading as a listed one.
        _ => ("unknown", None),
    };
    let mut body = format!("task: {}\nstatus: {status_word}", snapshot.task_id);
    if let Some(code) = exit_code {
        let _ = write!(body, " (exit {code})");
    }
    if kill == KillRequest::FinishedFirst {
        body.push_str("\n(already finished; nothing left to kill)");
    }
    body.push_str("\n---\n");
    let tail = redactor.map_or(Cow::Borrowed(snapshot.output.as_str()), |redactor| {
        redactor.redact(Some(session), &snapshot.output)
    });
    body.push_str(&tail);
    ToolOutcome::Succeeded {
        value: serde_json::json!({
            "task_id": snapshot.task_id,
            "status": status_word,
            "exit_code": exit_code,
        }),
        content: vec![ContentBlock::Text { text: body }],
        provenance: builtin_provenance(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::background::BackgroundSpawnFailure;
    use prax_contract::error::Error;
    use prax_contract::tool::CancellationToken;
    use std::sync::Mutex;

    /// A registry double with one running and one completed task. The
    /// kill log lives OUTSIDE the registry (shared with the test), so
    /// the tool can hold the plain seam object while the test reads
    /// what reached the registry.
    struct FakeRegistry {
        killed: Arc<Mutex<Vec<String>>>,
    }

    impl BackgroundRegistry for FakeRegistry {
        fn spawn(
            &self,
            _agent: &AgentId,
            _command: &str,
        ) -> Result<String, BackgroundSpawnFailure> {
            Ok("bg-1".to_owned())
        }

        fn snapshot(&self, _agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
            Some(BackgroundTaskSnapshot {
                task_id: task_id.to_owned(),
                status: match task_id {
                    "bg-1" => BackgroundTaskStatus::Running,
                    "bg-2" => BackgroundTaskStatus::Completed { exit_code: Some(3) },
                    _ => return None,
                },
                output: "the tail\n".to_owned(),
            })
        }

        fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
            self.killed
                .lock()
                .expect("killed lock poisoned")
                .push(task_id.to_owned());
            let mut snapshot = self.snapshot(agent, task_id)?;
            // A real registry marks a killed RUNNING task as Killed; a
            // finished task kills as a no-op and keeps its finish.
            if snapshot.status == BackgroundTaskStatus::Running {
                snapshot.status = BackgroundTaskStatus::Killed;
            }
            Some(snapshot)
        }
    }

    fn fake_registry() -> Arc<dyn BackgroundRegistry> {
        Arc::new(FakeRegistry {
            killed: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn ctx() -> ToolContext {
        let id = uuid::Uuid::new_v4();
        ToolContext {
            session: prax_contract::session::SessionId(id),
            agent: AgentId(id),
            cancellation: CancellationToken::new(),
        }
    }

    fn text_of(outcome: &ToolOutcome) -> String {
        let ToolOutcome::Succeeded { content, .. } = outcome else {
            panic!("expected a succeeded outcome, got {outcome:?}");
        };
        match content.first() {
            Some(ContentBlock::Text { text }) => text.clone(),
            other => panic!("no text block, got {other:?}"),
        }
    }

    #[test]
    fn a_read_reports_status_and_tail() {
        let registry = fake_registry();
        let tool = TaskOutputTool::new(registry);
        let text = text_of(
            &tool
                .invoke_with_session(
                    &ctx(),
                    &serde_json::json!({
                        "task_id": "bg-1",
                    }),
                )
                .expect("session-aware"),
        );
        assert!(text.contains("task: bg-1"), "{text}");
        assert!(text.contains("status: running"), "{text}");
        assert!(text.contains("the tail"), "{text}");
    }

    #[test]
    fn a_completed_task_carries_its_exit_code() {
        let tool = TaskOutputTool::new(fake_registry());
        let outcome = tool
            .invoke_with_session(&ctx(), &serde_json::json!({ "task_id": "bg-2" }))
            .expect("session-aware");
        assert!(
            text_of(&outcome).contains("status: completed (exit 3)"),
            "{outcome:?}"
        );
        let ToolOutcome::Succeeded { value, .. } = outcome else {
            panic!("expected succeeded");
        };
        assert_eq!(value["exit_code"], 3);
        assert_eq!(value["status"], "completed");
    }

    #[test]
    fn a_kill_reports_killed_and_notes_a_finished_task() {
        let killed = Arc::new(Mutex::new(Vec::new()));
        let seam: Arc<dyn BackgroundRegistry> = Arc::new(FakeRegistry {
            killed: Arc::clone(&killed),
        });
        let tool = TaskOutputTool::new(seam);
        let text = text_of(
            &tool
                .invoke_with_session(
                    &ctx(),
                    &serde_json::json!({
                        "task_id": "bg-1",
                        "kill": true,
                    }),
                )
                .expect("session-aware"),
        );
        assert!(text.contains("status: killed"), "{text}");
        assert_eq!(
            *killed.lock().expect("killed lock poisoned"),
            vec!["bg-1".to_owned()],
            "the kill reached the registry"
        );
        // A kill on a finished task is reported as what it was.
        let text = text_of(
            &tool
                .invoke_with_session(
                    &ctx(),
                    &serde_json::json!({
                        "task_id": "bg-2",
                        "kill": true,
                    }),
                )
                .expect("session-aware"),
        );
        assert!(
            text.contains("already finished; nothing left to kill"),
            "{text}"
        );
    }

    #[test]
    fn an_unknown_task_is_invalid_input_never_a_crash() {
        let tool = TaskOutputTool::new(fake_registry());
        for arguments in [
            serde_json::json!({ "task_id": "bg-99" }),
            serde_json::json!({}),
            serde_json::json!({ "task_id": "" }),
            serde_json::json!({ "task_id": "bg-1", "kill": "yes" }),
        ] {
            let outcome = tool
                .invoke_with_session(&ctx(), &arguments)
                .expect("session-aware");
            assert!(
                matches!(
                    &outcome,
                    ToolOutcome::Failed {
                        error: Error::InvalidInput { .. },
                        ..
                    }
                ),
                "{arguments} is invalid input, got {outcome:?}"
            );
        }
    }

    #[test]
    fn a_sessionless_invoke_is_invalid() {
        let tool = TaskOutputTool::new(fake_registry());
        let outcome = tool.invoke(serde_json::json!({ "task_id": "bg-1" }));
        assert!(matches!(
            &outcome,
            ToolOutcome::Failed {
                error: Error::InvalidInput { .. },
                ..
            }
        ));
    }

    /// RED (fx2-allowlist-redact, HIGH): the background-task tail was
    /// presented UNREDACTED — a secret the operator had in the
    /// environment (captured under a secret-shaped name) leaked verbatim
    /// into the transcript whenever a background task echoed it. The
    /// tail must pass through the SAME redactor as every other built
    /// output (`crate::redact`), operator captures and session-tracked
    /// exports both.
    #[test]
    fn the_task_tail_passes_through_the_redactor() {
        struct LeakyRegistry;
        impl BackgroundRegistry for LeakyRegistry {
            fn spawn(
                &self,
                _agent: &AgentId,
                _command: &str,
            ) -> Result<String, BackgroundSpawnFailure> {
                Ok("bg-leak".to_owned())
            }

            fn snapshot(&self, _agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
                Some(BackgroundTaskSnapshot {
                    task_id: task_id.to_owned(),
                    status: BackgroundTaskStatus::Running,
                    output: "deploy key is zzz-leaky-secret-9\n".to_owned(),
                })
            }

            fn kill(&self, agent: &AgentId, task_id: &str) -> Option<BackgroundTaskSnapshot> {
                self.snapshot(agent, task_id)
            }
        }
        let tool = TaskOutputTool::new(Arc::new(LeakyRegistry))
            .with_redactor(Arc::new(Redactor::with_secrets(&["zzz-leaky-secret-9"])));
        let text = text_of(
            &tool
                .invoke_with_session(&ctx(), &serde_json::json!({ "task_id": "bg-leak" }))
                .expect("session-aware"),
        );
        assert!(
            text.contains("[redacted]"),
            "the captured secret is masked in the tail: {text}"
        );
        assert!(
            !text.contains("zzz-leaky-secret-9"),
            "the captured secret must never reach the transcript verbatim: {text}"
        );
    }
}
