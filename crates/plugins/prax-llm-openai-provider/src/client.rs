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

    /// Feed one parsed SSE payload; returns every chunk the frame
    /// carried, to forward live. One frame can carry several — some
    /// backends fold usage into the last content frame — and each of
    /// them is model-visible stream text.
    ///
    /// # Errors
    ///
    /// Returns [`LlmFailure`] when the payload is not a valid chunk.
    pub fn feed(&mut self, payload: &str) -> Result<Vec<LlmChunk>, LlmFailure> {
        let value: serde_json::Value = serde_json::from_str(payload)
            .map_err(|error| self.transport_failure(format!("malformed chunk: {error}")))?;
        let mut out: Vec<LlmChunk> = Vec::new();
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
            out.push(chunk);
        }
        if let Some(text) = delta.get("content").and_then(serde_json::Value::as_str) {
            let chunk = LlmChunk::TextDelta {
                index: 0,
                fragment: text.to_owned(),
            };
            self.chunks.push(chunk.clone());
            out.push(chunk);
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
            out.push(chunk);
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

    /// Assemble the complete attempt. Tool-call arguments travel RAW: the
    /// contract keeps the model's own argument text (contract §3) and the
    /// agent loop settles an unparseable call as a failed tool result with
    /// the model's call id — making malformed arguments fatal HERE killed
    /// the whole turn before that designed settlement could run.
    ///
    /// # Errors
    ///
    /// [`LlmFailure`] when a tool call never received an id or a function
    /// name: nothing can answer or dispatch it consistently, so the attempt
    /// carries no executable call.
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
                    self.protocol_failure("tool call fragment stream never carried a call id")
                );
            };
            let Some(name) = &accumulator.name else {
                return Err(self
                    .protocol_failure("tool call fragment stream never carried a function name"));
            };
            content.push(ContentBlock::ToolCall {
                id: call_id.clone(),
                name: name.clone(),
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

    /// A genuine transport death: the connection ended before the
    /// attempt completed (malformed bytes on the wire, a mid-stream
    /// close, assembly before the terminal frame arrived).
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

    /// A deterministic protocol violation: the transport DELIVERED the
    /// stream, and what it carried breaks the streaming contract (e.g. a
    /// tool call that never received a function name or call id). Named
    /// [`FailureKind::Protocol`] — not `TransportClosed` — so callers
    /// never read a provider wire bug as a transient transport death.
    fn protocol_failure(&self, message: impl Into<String>) -> LlmFailure {
        LlmFailure {
            message: prax_contract::error::SafeString(message.into()),
            code: prax_contract::error::ProviderFailureCode("protocol".to_owned()),
            kind: FailureKind::Protocol,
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

    pub(crate) fn feed_event(&mut self, event: SseEvent) -> Result<Vec<LlmChunk>, LlmFailure> {
        match event {
            SseEvent::Data(payload) => self.feed(&payload),
            SseEvent::Done => {
                self.finish();
                Ok(vec![LlmChunk::Finish {
                    reason: self.finished.clone().unwrap_or(FinishReason::Stop),
                }])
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{Flavor, RouteConfig};

    fn attempt() -> Attempt {
        Attempt::new(
            RouteConfig {
                name: "mock".to_owned(),
                base_url: "http://127.0.0.1:1".to_owned(),
                api_key_env: "TEST".to_owned(),
                model: "m".to_owned(),
                flavor: Flavor::OpenAi,
            },
            ProviderRequestId("test".to_owned()),
        )
    }

    #[test]
    fn malformed_tool_call_arguments_travel_raw_for_settlement() {
        // Real models occasionally emit truncated JSON. The attempt must
        // assemble with the raw arguments so the agent loop can settle the
        // call as a failed tool result; a fatal error here killed the whole
        // turn instead (DriverError::ModelFatal on one bad call).
        let mut attempt = attempt();
        attempt
            .feed(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"builtin/run","arguments":"{\"broken"}}]}}]}"#,
            )
            .expect("feeds");
        attempt.finish();
        let assembled = attempt.assemble().expect("raw arguments are not fatal");
        match &assembled.content[0] {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => {
                assert_eq!(id.0, "call_1");
                assert_eq!(name, "builtin/run");
                assert_eq!(arguments, "{\"broken", "the raw text is preserved");
            }
            other => panic!("expected a tool call block, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_without_an_id_stays_a_protocol_failure() {
        // No id means no tool result can ever match the call; surfacing it
        // would reintroduce the orphan-tool-call wire violation.
        let mut attempt = attempt();
        attempt
            .feed(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"builtin/run","arguments":"{}"}}]}}]}"#,
            )
            .expect("feeds");
        attempt.finish();
        let failure = attempt
            .assemble()
            .expect_err("a call with no id cannot be answered");
        assert!(
            failure
                .message
                .to_string()
                .contains("never carried a call id")
        );
        // The transport DELIVERED the stream; what it carried broke the
        // streaming contract — a deterministic protocol fact, not a
        // transient transport death the retry policy might wait on.
        assert_eq!(
            failure.kind,
            FailureKind::Protocol,
            "a missing call id is a protocol violation, got {:?}",
            failure.kind
        );
        assert_eq!(failure.code.0, "protocol");
    }

    #[test]
    fn tool_call_without_a_name_is_a_protocol_failure() {
        // A call with no name cannot be dispatched: dispatching the empty
        // string would only surface downstream as a misleading
        // "unknown tool ``" refusal, hiding the protocol failure here.
        let mut attempt = attempt();
        attempt
            .feed(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"arguments":"{}"}}]}}]}"#,
            )
            .expect("feeds");
        attempt.finish();
        let failure = attempt
            .assemble()
            .expect_err("a call with no name cannot be dispatched");
        assert!(
            failure
                .message
                .to_string()
                .contains("never carried a function name")
        );
        assert_eq!(
            failure.kind,
            FailureKind::Protocol,
            "a missing function name is a protocol violation, got {:?}",
            failure.kind
        );
        assert_eq!(failure.code.0, "protocol");
    }
}
