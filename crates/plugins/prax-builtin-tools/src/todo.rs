//! `builtin/todo` — the model's task list, Claude-Code parity (the
//! `TodoWrite` shape). WHOLE-LIST replacement per call: every call
//! carries the FULL list (`[{content, status}]`, status one of
//! `pending`, `in_progress`, `completed`), never a delta. The list
//! persists as an additive session event ([`SessionEventData::Todo`]),
//! so the newest such event in the log IS the list — the TUI status
//! line reads it back from there, and an older build replays the event
//! as an ignorable unknown.

use std::fmt::Write as _;
use std::sync::Arc;

use prax_contract::llm::ContentBlock;
use prax_contract::session::{
    SessionEventData, SessionStore, TodoItem, TodoList, TodoStatus, now_millis,
};
use prax_contract::tool::{Scheduling, ToolContext, ToolDefinition, ToolImpl, ToolOutcome};

use crate::builtin_provenance;
use crate::invalid;
use crate::named_tool;

/// How many items one list may carry (the Claude-Code guidance is "3-7
/// items"; a hard ceiling keeps one call from flooding the log).
const MAX_ITEMS: usize = 50;

/// The `builtin/todo` tool: the model maintains its task list through
/// it. No external effect, no ledger transaction — the durable state is
/// the session event itself.
pub struct TodoTool {
    sessions: Arc<dyn SessionStore>,
}

impl std::fmt::Debug for TodoTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TodoTool").finish_non_exhaustive()
    }
}

impl TodoTool {
    /// Build over the session-store seam (the state's durable home).
    #[must_use]
    pub fn new(sessions: Arc<dyn SessionStore>) -> Self {
        Self { sessions }
    }

    /// Parse the call's `todos` array: each item needs a non-empty
    /// `content` string and a `status` in the closed set. `Err` is the
    /// invalid-argument feedback naming the offending item.
    fn parse_list(arguments: &serde_json::Value) -> Result<Vec<TodoItem>, String> {
        let Some(items) = arguments.get("todos").and_then(|value| value.as_array()) else {
            return Err(
                "todo requires a `todos` array of {content, status} items — \
                 the WHOLE list, replacing the previous one"
                    .to_owned(),
            );
        };
        if items.len() > MAX_ITEMS {
            return Err(format!(
                "todo: {} items is over the {MAX_ITEMS} item ceiling — keep \
                 the list to the steps of the CURRENT task",
                items.len()
            ));
        }
        items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let content = item
                    .get("content")
                    .and_then(|value| value.as_str())
                    .filter(|content| !content.trim().is_empty())
                    .ok_or_else(|| {
                        format!(
                            "todo item {index}: needs a non-empty `content` \
                             string, got {item}"
                        )
                    })?;
                let status = item
                    .get("status")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        format!("todo item {index}: needs a `status` string, got {item}")
                    })?;
                let status = match status {
                    "pending" => TodoStatus::Pending,
                    "in_progress" => TodoStatus::InProgress,
                    "completed" => TodoStatus::Completed,
                    other => {
                        return Err(format!(
                            "todo item {index}: `status` must be one of \
                             pending | in_progress | completed, got {other:?}"
                        ));
                    }
                };
                Ok(TodoItem {
                    content: content.to_owned(),
                    status,
                })
            })
            .collect()
    }
}

impl ToolImpl for TodoTool {
    fn definition(&self) -> ToolDefinition {
        named_tool(
            "todo",
            "Maintain your task list: pass the WHOLE list every call \
             ([{content, status: pending|in_progress|completed}]); it \
             replaces the previous one and shows in the status line",
            &[(
                "todos",
                "array",
                "The full task list: [{content: string, status: \
                 \"pending\"|\"in_progress\"|\"completed\"}]",
            )],
            &["todos"],
        )
        .with_scheduling(Scheduling::Parallel)
    }

    fn invoke(&self, _arguments: serde_json::Value) -> ToolOutcome {
        invalid(
            "todo needs a session context (the list persists as a session \
             event); it cannot run session-less",
        )
    }

    fn invoke_with_session(
        &self,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> Option<ToolOutcome> {
        let items = match Self::parse_list(arguments) {
            Ok(items) => items,
            Err(reason) => return Some(invalid(&reason)),
        };
        let list = TodoList {
            items: items.clone(),
        };
        let handle = match self.sessions.open(&ctx.session) {
            Ok(handle) => handle,
            Err(error) => {
                return Some(invalid(&format!(
                    "todo could not open the session's log: {error}"
                )));
            }
        };
        if let Err(error) = handle.append(vec![SessionEventData::Todo(list)], now_millis()) {
            return Some(invalid(&format!(
                "todo could not persist the list: {error}"
            )));
        }
        let done = items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        let mut text = format!(
            "todo list saved ({} item(s), {done} completed):",
            items.len()
        );
        for (index, item) in items.iter().enumerate() {
            let mark = match item.status {
                TodoStatus::Pending => " ",
                TodoStatus::InProgress => "*",
                TodoStatus::Completed => "x",
            };
            let _ = writeln!(text, "\n{mark} {}. {}", index + 1, item.content);
        }
        Some(ToolOutcome::Succeeded {
            value: serde_json::json!({
                "items": items.len(),
                "completed": done,
            }),
            content: vec![ContentBlock::Text { text }],
            provenance: builtin_provenance(),
        })
    }

    fn self_gated(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::session::SessionId;
    use prax_contract::tool::CancellationToken;
    use prax_sessions::core::{InMemorySink, SessionCore};

    fn rig() -> (TodoTool, SessionId) {
        let sessions: Arc<dyn SessionStore> =
            Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
        let session = sessions.create(None, now_millis()).expect("session").id();
        (TodoTool::new(Arc::clone(&sessions)), session)
    }

    fn ctx(session: &SessionId) -> ToolContext {
        ToolContext {
            session: SessionId(session.0),
            agent: prax_contract::session::AgentId(uuid::Uuid::new_v4()),
            cancellation: CancellationToken::new(),
        }
    }

    fn text_of(outcome: &ToolOutcome) -> String {
        let ToolOutcome::Succeeded { content, .. } = outcome else {
            panic!("expected success, got {outcome:?}");
        };
        match content.first() {
            Some(ContentBlock::Text { text }) => text.clone(),
            other => panic!("no text block, got {other:?}"),
        }
    }

    #[test]
    fn todo_tool_round_trips_the_whole_list() {
        let (tool, session) = rig();
        let outcome = tool
            .invoke_with_session(
                &ctx(&session),
                &serde_json::json!({ "todos": [
                    { "content": "read the file", "status": "completed" },
                    { "content": "fix the bug", "status": "in_progress" },
                    { "content": "run tests", "status": "pending" },
                ]}),
            )
            .expect("session-aware call");
        let text = text_of(&outcome);
        assert!(text.contains("3 item(s), 1 completed"), "{text}");
        assert!(text.contains("x 1. read the file"), "{text}");
        assert!(text.contains("* 2. fix the bug"), "{text}");

        // The durable state: the newest Todo event IS the list.
        let handle = tool.sessions.open(&session).expect("opens");
        let list = handle
            .events(None)
            .into_iter()
            .find_map(|event| match event.data {
                SessionEventData::Todo(list) => Some(list),
                _ => None,
            })
            .expect("the list persisted as a session event");
        assert_eq!(
            list.items,
            vec![
                TodoItem {
                    content: "read the file".to_owned(),
                    status: TodoStatus::Completed,
                },
                TodoItem {
                    content: "fix the bug".to_owned(),
                    status: TodoStatus::InProgress,
                },
                TodoItem {
                    content: "run tests".to_owned(),
                    status: TodoStatus::Pending,
                },
            ],
            "the event carries the whole list verbatim"
        );

        // A second call REPLACES the list wholesale.
        let outcome = tool
            .invoke_with_session(
                &ctx(&session),
                &serde_json::json!({ "todos": [
                    { "content": "only step left", "status": "pending" },
                ]}),
            )
            .expect("session-aware call");
        let text = text_of(&outcome);
        assert!(text.contains("1 item(s)"), "{text}");
        let lists: Vec<TodoList> = handle
            .events(None)
            .into_iter()
            .filter_map(|event| match event.data {
                SessionEventData::Todo(list) => Some(list),
                _ => None,
            })
            .collect();
        assert_eq!(lists.len(), 2, "each call appended one event");
        assert_eq!(
            lists[1].items,
            vec![TodoItem {
                content: "only step left".to_owned(),
                status: TodoStatus::Pending,
            }],
            "the newest event is the whole replacement list"
        );
    }

    #[test]
    fn a_bad_status_or_empty_content_is_invalid_argument_feedback() {
        let (tool, session) = rig();
        let outcome = tool
            .invoke_with_session(
                &ctx(&session),
                &serde_json::json!({ "todos": [
                    { "content": "x", "status": "done" },
                ]}),
            )
            .expect("session-aware call");
        let ToolOutcome::Failed { content, .. } = outcome else {
            panic!("a bad status must be refused, got {outcome:?}");
        };
        let text = match content.first() {
            Some(ContentBlock::Text { text }) => text.clone(),
            other => panic!("no text, got {other:?}"),
        };
        assert!(
            text.contains("pending | in_progress | completed"),
            "names the closed set: {text}"
        );
    }
}
