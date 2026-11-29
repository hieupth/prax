//! Chat backends: where turns run. Production runs over the frontend
//! gateway ([`crate::gateway::GatewayBackend`]; the UI reaches the
//! agent ONLY through the gateway); tests script the outcomes through
//! this trait — it is the UI's test seam.

use prax_contract::session::SessionId;

/// One settled tool call, as the transcript fills it in. A streamed
/// tool block carries only the call — the call lands the moment it is
/// ledgered, before any result exists — so the body lands with the
/// settled report.
#[derive(Debug, Clone)]
pub struct SettledTool {
    /// The tool name the call streamed under.
    pub name: String,
    /// The bounded result body (the tool's model-visible text).
    pub body: String,
}

/// What a completed turn reports back to the UI.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// The final assistant text ("" when the turn ended without one).
    pub final_text: String,
    /// How many steps the turn took.
    pub steps: usize,
    /// The turn's settled tool calls (name + bounded body), in ledger
    /// order. Streamed tool blocks fill their empty bodies from this
    /// list when the turn settles.
    pub tools: Vec<SettledTool>,
    /// The settled turn's token usage, summed over its attempts
    /// (prompt + completion). `None` when the provider sent no usage.
    pub usage: Option<prax_contract::llm::TokenUsage>,
    /// The agent's task list after the turn (completed/total from the
    /// newest `todo` session event) — the status line shows it; `None`
    /// while the session never made a list.
    pub todo: Option<(usize, usize)>,
}

/// One item of the fine-grained stream
/// ([`ChatBackend::run_turn_streaming`]): a transcript block to
/// append, or a settled tool body for a call streamed earlier this
/// turn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamEvent {
    /// Append this block (a streamed tool call header, assistant text,
    /// a note).
    Block(crate::blocks::Block),
    /// A tool call's result settled MID-TURN (the driver's
    /// `TurnEvent::ToolResult`, or the wire's committed `tool/result`):
    /// `nth` is the call's ordinal among the turn's ledgered tool
    /// calls — the order the tool blocks stream in — and `body_tail`
    /// the bounded result text, so the UI fills the nth streamed tool
    /// block in place.
    ToolBody {
        /// The call's ordinal among the turn's tool calls.
        nth: usize,
        /// The bounded tail of the result's model-visible text.
        body_tail: String,
    },
}

/// Where turns run: the gateway client in production, scripted fakes
/// in tests.
///
/// Every method takes `&self` so one backend instance can be shared
/// between the turn worker (`run_turn`) and the UI thread (`cancel`
/// must reach a live turn — see `cancel`).
pub trait ChatBackend: Send + Sync + 'static {
    /// Mint (or return) the conversation's session id. The id is the
    /// backend's own — a fabricated one opens nothing (hunt: the
    /// driver failed every turn with "session does not exist").
    ///
    /// # Errors
    ///
    /// Agent creation refused, human-readable.
    fn new_session(&self) -> Result<SessionId, String>;

    /// Force-mint a NEW durable conversation, ignoring any cached
    /// session (the `/session` path — the durable `/clear`). The
    /// default is the same mint as [`ChatBackend::new_session`]; a
    /// backend with a cached conversation overrides it to forget that
    /// cache first.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — agent or session creation
    /// refused — human-readable.
    fn new_conversation(&self) -> Result<SessionId, String> {
        self.new_session()
    }

    /// Compact one session now. The human-readable outcome (or
    /// refusal) lands in the transcript as a note. The default refuses
    /// honestly: only a backend with a compaction path resolves one.
    ///
    /// # Errors
    ///
    /// The compaction refused — human-readable, never a panic.
    fn compact_session(&self, _session: &SessionId) -> Result<String, String> {
        Err("backend này không có bộ nén ngữ cảnh".to_owned())
    }

    /// The ACTIVE permission mode name. The status line seeds from it
    /// at attach and `/mode` keeps it current. The default is the
    /// headless posture: a backend that does not manage modes (test
    /// rigs) runs ungated.
    fn mode(&self) -> String {
        "permissive".to_owned()
    }

    /// Whether this backend's workspace is trusted in this session —
    /// the gate the `/mode` path reads: an untrusted workspace is not
    /// OFFERED a switch at all (the command shows one honest note
    /// until `/trust`). The default is trusted: backends without a
    /// workspace-trust concept (test rigs, the scripted binary) run
    /// the full cycle.
    fn is_trusted(&self) -> bool {
        true
    }

    /// Switch the permission posture to `mode` (the `/mode` path); the
    /// human-readable confirmation lands in the transcript as a note.
    /// The default refuses honestly: only a backend over a live policy
    /// can switch.
    ///
    /// # Errors
    ///
    /// The backend cannot switch — human-readable, and nothing
    /// changed.
    fn set_mode(&self, _mode: &str) -> Result<String, String> {
        Err("backend này không có công tắc chế độ".to_owned())
    }

    /// Trust this workspace (the `/trust` path) and lift the
    /// restricted posture. The human-readable confirmation lands in
    /// the transcript as a note. The default refuses honestly: only a
    /// backend over a trust seam can trust one.
    ///
    /// # Errors
    ///
    /// The backend cannot trust — human-readable, and nothing
    /// changed.
    fn trust_workspace(&self) -> Result<String, String> {
        Err("backend này không có workspace để tin cậy".to_owned())
    }

    /// Undo the session's MOST RECENT rewritable file mutation — one
    /// command, no interactive picker (the `/rewind` path); the
    /// human-readable outcome lands in the transcript as a note. The
    /// default refuses honestly.
    ///
    /// # Errors
    ///
    /// The backend cannot rewind — human-readable, and nothing
    /// changed.
    fn rewind_latest(&self, _session: &SessionId) -> Result<String, String> {
        Err("backend này không có công cụ hoàn tác".to_owned())
    }

    /// Run one user message to settlement, streaming interim facts into
    /// the transcript through `sink`. `Send` because the sink rides the
    /// (spawnable) turn future.
    ///
    /// # Errors
    ///
    /// Whatever the backend cannot fulfill — model failure, gateway
    /// refusal — as a human-readable string.
    fn run_turn(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(crate::blocks::Block) + Send),
    ) -> Result<TurnOutcome, String>;

    /// Run one user message to settlement, streaming tool calls,
    /// assistant text AND settled tool bodies into `sink` AS THEY LAND
    /// (mid-turn), not just at settlement. The default delegates to
    /// [`ChatBackend::run_turn`] with a blocks-only view — backends
    /// that only implement `run_turn` keep their exact behavior;
    /// backends with a finer-grained stream (the gateway client, via
    /// the SSE pump) override this.
    ///
    /// # Errors
    ///
    /// Same as [`ChatBackend::run_turn`].
    fn run_turn_streaming(
        &self,
        session: &SessionId,
        text: &str,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<TurnOutcome, String> {
        let mut forward = |block| sink(StreamEvent::Block(block));
        self.run_turn(session, text, &mut forward)
    }

    /// Ask this backend to cancel the running turn (best effort).
    /// Callable from any thread while `run_turn` is in flight; the
    /// target is the agent this backend created — not a derived or
    /// zero id (hunt: cancelling `AgentId(nil)` cancelled nothing).
    fn cancel(&self);

    /// A short label for the status line (the model name).
    fn label(&self) -> String;
}

/// The status-line label while the workspace is not yet trusted: what
/// the status line's mode slot shows until `/trust` lifts the
/// restricted posture. The renderer reads it to give the restricted
/// posture its prominent treatment.
pub(crate) const UNTRUSTED_MODE_LABEL: &str = "chưa tin cậy";

/// A reopened conversation's replay: the persisted transcript as
/// blocks, plus how many turns the log already holds.
#[derive(Debug, Clone)]
pub struct ReplayedConversation {
    /// The persisted conversation, replayed as transcript blocks.
    pub blocks: Vec<crate::blocks::Block>,
    /// The number of turns the log holds — the ordinal the next
    /// settled turn continues from.
    pub turns: u64,
    /// The session's task list (completed/total) as the log's newest
    /// `todo` event holds it; `None` when the session never made one.
    pub todo: Option<(usize, usize)>,
}

/// Longest transcript body a settled tool carries — the renderer shows
/// 20 lines when a block expands, so anything past this is cut with a
/// marker.
const MAX_TOOL_BODY_CHARS: usize = 2_000;

/// The transcript body for a settled tool outcome: the model-visible
/// text (its Text blocks joined), with an honest line for outcomes
/// that carry none. Bounded by [`MAX_TOOL_BODY_CHARS`].
pub(crate) fn tool_body(outcome: prax_contract::tool::ToolOutcome) -> String {
    let text = match outcome {
        prax_contract::tool::ToolOutcome::Succeeded { content, .. }
        | prax_contract::tool::ToolOutcome::Failed { content, .. } => content_text(&content),
        prax_contract::tool::ToolOutcome::NotStarted => {
            "(tool không chạy: bị chặn trước khi điều phối)".to_owned()
        }
        prax_contract::tool::ToolOutcome::UnknownEffect { .. } => {
            "(hiệu ứng chưa xác nhận)".to_owned()
        }
        _ => String::new(),
    };
    let text = if text.is_empty() {
        "(không có nội dung)".to_owned()
    } else {
        text
    };
    // Sanitize BEFORE the bound cut (the same gate every block passes
    // at insertion): a sequence straddling the cut can never leave half
    // of itself behind.
    let text = crate::sanitize::sanitize_terminal_text(&text);
    if text.chars().count() <= MAX_TOOL_BODY_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_TOOL_BODY_CHARS).collect();
    format!("{cut}\n… (cắt bớt)")
}

/// The Text blocks of a content list, joined by newlines.
pub(crate) fn content_text(content: &[prax_contract::llm::ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The persisted events as transcript blocks: user and assistant
/// messages, tool calls with their settled bodies filled in, system
/// messages as notes. Structural events (turn/step brackets, compaction
/// markers, ledger records) render nothing — the transcript is the
/// conversation, not the bookkeeping.
pub(crate) fn replay_blocks(
    events: &[prax_contract::session::SessionEvent],
) -> Vec<crate::blocks::Block> {
    use prax_contract::session::SessionEventData as Event;
    let mut blocks: Vec<crate::blocks::Block> = Vec::new();
    // Call id → index of the replayed tool block, so each settled
    // result fills the body of its own call (the pairing, replay
    // edition).
    let mut calls: Vec<(prax_contract::tool::ToolCallId, usize)> = Vec::new();
    for event in events {
        match &event.data {
            Event::UserMessage { message, .. } => {
                if let prax_contract::llm::RequestMessage::User { content } = message
                    && !content.is_empty()
                {
                    let text = content_text(content);
                    if !text.is_empty() {
                        blocks.push(crate::blocks::Block::User(text));
                    }
                }
            }
            Event::AssistantMessage { content, .. } => {
                let text = content_text(content);
                if !text.is_empty() {
                    blocks.push(crate::blocks::Block::Assistant(text));
                }
            }
            Event::SystemMessage { message, .. } => {
                blocks.push(crate::blocks::Block::Note(message.clone()));
            }
            Event::ToolCall {
                call,
                name,
                arguments,
                ..
            } => {
                calls.push((call.clone(), blocks.len()));
                blocks.push(crate::blocks::Block::ToolCall {
                    name: name.clone(),
                    summary: summarize_arguments(arguments),
                    body: String::new(),
                    expanded: false,
                });
            }
            Event::ToolResult { call, outcome, .. } => {
                if let Some(&(_, index)) = calls.iter().find(|(settled, _)| settled == call)
                    && let crate::blocks::Block::ToolCall { body, .. } = &mut blocks[index]
                {
                    *body = tool_body(outcome.clone());
                }
            }
            _ => {}
        }
    }
    blocks
}

/// A bounded one-line summary of a tool call's arguments — the same
/// shape the driver's live stream emits (compact JSON when they parse,
/// trimmed raw text otherwise), so a replayed tool line looks like the
/// streamed one.
pub(crate) fn summarize_arguments(raw: &str) -> String {
    const LIMIT: usize = 120;
    // Sanitize before the parse AND the cut: raw escape bytes would
    // fail the JSON parse (dropping the compact-JSON shape) and a cut
    // sequence could otherwise leave its parameter garbage visible.
    let raw = crate::sanitize::sanitize_terminal_text(raw);
    let compact = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => value.to_string(),
        Err(_) => raw.trim().to_owned(),
    };
    if compact.chars().count() <= LIMIT {
        return compact;
    }
    let mut cut: String = compact.chars().take(LIMIT).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    /// The truncation points sanitize FIRST (the same gate every block
    /// passes at insertion): a sequence straddling the bound cannot
    /// leave its introducer or parameter garbage behind, and the bound
    /// itself still cuts.
    #[test]
    fn tool_body_sanitizes_before_the_bound_cut() {
        use prax_contract::tool::{Provenance, ToolOutcome};
        let body = |text: &str| {
            super::tool_body(ToolOutcome::Succeeded {
                value: serde_json::Value::Null,
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: text.to_owned(),
                }],
                provenance: Provenance {
                    provider: "test".to_owned(),
                    operation: None,
                    policy: None,
                },
            })
        };
        // A sequence starting just before the bound: a
        // sanitize-after-cut order would keep the introducer in the cut
        // text.
        let straddling = format!(
            "{}\u{1b}]52;c;PWNED\u{7}tail",
            "a".repeat(super::MAX_TOOL_BODY_CHARS - 10)
        );
        let cut = body(&straddling);
        assert!(!cut.contains('\u{1b}'), "ESC survived the cut: {cut:?}");
        assert!(!cut.contains("]52;"), "OSC body survived the cut: {cut:?}");
        assert!(
            cut.contains("tail"),
            "text after the sequence kept: {cut:?}"
        );
        // The bound itself still applies to clean text: the marker text
        // sits just inside the kept region, filler beyond the bound.
        let long = format!(
            "{}TAIL{}",
            "a".repeat(super::MAX_TOOL_BODY_CHARS - 4),
            "x".repeat(60)
        );
        let bound = body(&long);
        let expected = super::MAX_TOOL_BODY_CHARS + "\n… (cắt bớt)".chars().count();
        assert_eq!(bound.chars().count(), expected, "the bound still cuts");
        assert!(bound.contains("TAIL"), "the kept prefix still ends in text");
    }

    /// The argument summary sanitizes before its cut, and raw escape
    /// bytes (which would break the compact-JSON parse) stay out.
    #[test]
    fn argument_summary_sanitizes() {
        let summary = super::summarize_arguments("{\"command\":\"ls \u{1b}]0;T\u{7}\"}");
        assert!(
            !summary.contains('\u{1b}'),
            "ESC survived the summary: {summary:?}"
        );
        assert!(
            summary.contains("ls"),
            "the argument text kept: {summary:?}"
        );
    }
}
