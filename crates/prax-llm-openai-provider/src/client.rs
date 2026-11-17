//! The OpenAI-compatible streaming client: one POST per attempt, SSE
//! parsing, typed failures.
//!
//! Hard rules this client keeps (they are the provider's whole job):
//!
//! - **one POST per attempt** — a stream that dies mid-flight is an error;
//!   completing a response by re-POSTing is forbidden;
//! - **`[DONE]` is the terminal frame** — a transport close without it is
//!   `FailureKind::TransportClosed`, even if a finish reason was seen;
//! - **failures are typed** — 401 is `Unauthorized`, 429 is `RateLimited`
//!   (with `retry_after` from `Retry-After`), a 400 mentioning context
//!   length is `ContextOverflow` so the loop can compact instead of
//!   retrying blindly.

use std::time::Duration;

use prax_contract::llm::ProviderRequestId;
use prax_contract::llm::{
    ContentBlock, ContentBlocks, FailureKind, FinishReason, LlmChunk, LlmFailure, TokenUsage,
};
use prax_contract::tool::ToolCallId;

use crate::routes::RouteConfig;
use crate::sse::SseEvent;

/// Failure to even start an attempt.
#[derive(Debug, thiserror::Error)]
#[error("llm attempt cannot start: {kind:?} {message}")]
pub struct StartFailure {
    /// Normalized kind.
    pub kind: FailureKind,
    /// Client-safe message.
    pub message: String,
    /// HTTP status, when a response was received.
    pub status: Option<u16>,
    /// `Retry-After` hint, when the server sent one.
    pub retry_after: Option<Duration>,
}

/// The assembled result of one finished attempt — the CONTRACT type
/// (`prax_contract::llm::AssembledAttempt`), re-exported so existing
/// import paths keep working. The provider builds it; the agent loop
/// consumes it across the plugin boundary.
pub use prax_contract::llm::AssembledAttempt;

/// A streaming attempt: pull chunks until `Finish`, then optionally
/// [`assemble`](Self::assemble) the whole attempt.
pub struct Attempt {
    route: RouteConfig,
    request_id: ProviderRequestId,
    chunks: Vec<LlmChunk>,
    /// Tool-call fragments accumulated per call index.
    tool_calls: Vec<ToolCallAccumulator>,
    finished: Option<FinishReason>,
    usage: Option<TokenUsage>,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("route", &self.route.name)
            .field("chunks", &self.chunks.len())
            .field("finished", &self.finished.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct ToolCallAccumulator {
    call_id: Option<ToolCallId>,
    name: Option<String>,
    arguments: String,
}

impl Attempt {
    /// The provider request id for correlation.
    #[must_use]
    pub fn request_id(&self) -> &ProviderRequestId {
        &self.request_id
    }

    /// Feed one parsed SSE payload; returns chunks to forward live.
    ///
    /// # Errors
    ///
    /// Returns [`LlmFailure`] when the payload is not a valid chunk.
    pub fn feed(&mut self, payload: &str) -> Result<Option<LlmChunk>, LlmFailure> {
        let value: serde_json::Value = serde_json::from_str(payload)
            .map_err(|error| self.transport_failure(format!("malformed chunk: {error}")))?;
        let mut out: Option<LlmChunk> = None;
        let choice = value
            .pointer("/choices/0")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let delta = choice
            .get("delta")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        if let Some(text) = delta
            .get("reasoning_content")
            .and_then(serde_json::Value::as_str)
        {
            let chunk = LlmChunk::ReasoningDelta {
                index: 0,
                fragment: text.to_owned(),
            };
            self.chunks.push(chunk.clone());
            out = Some(chunk);
        }
        if let Some(text) = delta.get("content").and_then(serde_json::Value::as_str) {
            let chunk = LlmChunk::TextDelta {
                index: 0,
                fragment: text.to_owned(),
            };
            self.chunks.push(chunk.clone());
            out = Some(chunk);
        }
        if let Some(fragments) = delta
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
        {
            for fragment in fragments {
                self.feed_tool_fragment(fragment);
            }
        }
        if let Some(parsed) = value
            .get("usage")
            .filter(|usage| !usage.is_null())
            .and_then(parse_usage)
        {
            self.usage = Some(parsed);
            let chunk = LlmChunk::Usage(parsed);
            self.chunks.push(chunk.clone());
            out = Some(chunk);
        }
        if let Some(reason) = choice
            .get("finish_reason")
            .and_then(serde_json::Value::as_str)
            && self.finished.is_none()
        {
            {
                self.finished = Some(match reason {
                    "tool_calls" | "function_call" => FinishReason::ToolCalls,
                    "length" => FinishReason::MaxTokens,
                    other => self.finish_or_failure(other),
                });
            }
        }
        Ok(out)
    }

    fn finish_or_failure(&mut self, reason: &str) -> FinishReason {
        match reason {
            "content_filter" => FinishReason::Error {
                failure: self.transport_failure("content filtered by provider"),
            },
            _ => FinishReason::Stop,
        }
    }

    fn feed_tool_fragment(&mut self, fragment: &serde_json::Value) {
        let index = fragment
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .map_or(0, |index| usize::try_from(index).unwrap_or(0));
        while self.tool_calls.len() <= index {
            self.tool_calls.push(ToolCallAccumulator::default());
        }
        let accumulator = &mut self.tool_calls[index];
        if let Some(id) = fragment.get("id").and_then(serde_json::Value::as_str) {
            accumulator.call_id = Some(ToolCallId(id.to_owned()));
        }
        if let Some(name) = fragment
            .pointer("/function/name")
            .and_then(serde_json::Value::as_str)
        {
            accumulator.name = Some(name.to_owned());
        }
        if let Some(piece) = fragment
            .pointer("/function/arguments")
            .and_then(serde_json::Value::as_str)
        {
            accumulator.arguments.push_str(piece);
        }
    }

    /// Mark the terminal frame seen. No-op when already finished.
    pub fn finish(&mut self) {
        if self.finished.is_none() {
            self.finished = Some(FinishReason::Stop);
        }
    }

    /// Whether the terminal frame was seen.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.is_some()
    }

    /// Assemble the complete attempt. Tool-call arguments must parse as
    /// JSON — the model's call is not executable otherwise, and that is
    /// the caller's error to handle, not something to guess around.
    ///
    /// # Errors
    ///
    /// [`LlmFailure`] when a tool call's arguments are not valid JSON, or
    /// a tool call never received an id.
    pub fn assemble(&self) -> Result<AssembledAttempt, LlmFailure> {
        let mut content: ContentBlocks = Vec::new();
        let mut text = String::new();
        for chunk in &self.chunks {
            if let LlmChunk::TextDelta { fragment, .. } = chunk {
                text.push_str(fragment);
            }
        }
        if !text.is_empty() {
            content.push(ContentBlock::Text { text });
        }
        for accumulator in &self.tool_calls {
            let Some(call_id) = &accumulator.call_id else {
                return Err(
                    self.transport_failure("tool call fragment stream never carried a call id")
                );
            };
            if serde_json::from_str::<serde_json::Value>(&accumulator.arguments).is_err() {
                return Err(LlmFailure {
                    message: prax_contract::error::SafeString(format!(
                        "tool `{}` produced invalid JSON arguments: {}",
                        accumulator.name.as_deref().unwrap_or("?"),
                        accumulator.arguments
                    )),
                    code: prax_contract::error::ProviderFailureCode(
                        "invalid_tool_arguments".to_owned(),
                    ),
                    kind: FailureKind::InvalidRequest,
                    status: None,
                    provider_request_id: Some(self.request_id.clone()),
                    retry_after: None,
                });
            }
            content.push(ContentBlock::ToolCall {
                id: call_id.clone(),
                name: accumulator.name.clone().unwrap_or_default(),
                arguments: accumulator.arguments.clone(),
            });
        }
        let finish = self.finished.clone().unwrap_or_else(|| {
            // assemble() before Finish is a caller bug; be loud.
            FinishReason::Error {
                failure: self.transport_failure("assembled before the terminal frame"),
            }
        });
        Ok(AssembledAttempt {
            content,
            finish,
            usage: self.usage,
            chunks: self.chunks.clone(),
        })
    }

    fn transport_failure(&self, message: impl Into<String>) -> LlmFailure {
        LlmFailure {
            message: prax_contract::error::SafeString(message.into()),
            code: prax_contract::error::ProviderFailureCode("transport".to_owned()),
            kind: FailureKind::TransportClosed,
            status: None,
            provider_request_id: Some(self.request_id.clone()),
            retry_after: None,
        }
    }

    /// Begin an attempt (used by the service after a successful POST).
    pub(crate) fn new(route: RouteConfig, request_id: ProviderRequestId) -> Self {
        Self {
            route,
            request_id,
            chunks: Vec::new(),
            tool_calls: Vec::new(),
            finished: None,
            usage: None,
        }
    }

    pub(crate) fn feed_event(&mut self, event: SseEvent) -> Result<Option<LlmChunk>, LlmFailure> {
        match event {
            SseEvent::Data(payload) => self.feed(&payload),
            SseEvent::Done => {
                self.finish();
                Ok(Some(LlmChunk::Finish {
                    reason: self.finished.clone().unwrap_or(FinishReason::Stop),
                }))
            }
        }
    }
}

fn parse_usage(value: &serde_json::Value) -> Option<TokenUsage> {
    let field = |name: &str| value.get(name).and_then(serde_json::Value::as_u64);
    Some(TokenUsage {
        input: field("prompt_tokens")?,
        output: field("completion_tokens")?,
        cache_read: value
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(serde_json::Value::as_u64),
        cache_write: None,
        reasoning: value
            .get("completion_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64),
    })
}
