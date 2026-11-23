//! LLM and prompt boundary (contract §3).
//!
//! The provider accepts one [`LlmRequest`] per network attempt and streams
//! [`LlmChunk`]s back. Rules that the shapes enforce structurally:
//! reasoning text is optional provider data (never a recovery prerequisite),
//! tool-call arguments arrive as fragments and a call is executable only once
//! its arguments are complete and schema-valid, and `Finish` is the terminal
//! frame — transport close without it is an error even if a finish reason
//! was observed.

// ---------------------------------------------------------------------------
// GROUP — MODEL BOUNDARY
//
// Function: one model interaction: a request (`LlmRequest`), the stream of
// chunks that answer it, the assembly rules for tool-call fragments, and
// the provider-side correlation id (`ProviderRequestId`).
//
// Situation: mid-step, the driver sends one request per network attempt
// and the provider streams chunks back; a tool call arrives in argument
// fragments, the stream hiccups, and a failure must be matched back to
// the exact request that caused it.
//
// Mechanism:
// 1. One `LlmRequest` per network attempt; `LlmChunk`s stream back and
//    `Finish` is the terminal frame — transport close without it is an
//    error even when a finish reason was observed.
// 2. Tool-call arguments arrive as fragments; a call is executable only
//    once complete and schema-valid (the rules live in the types below).
// 3. Each network attempt carries a `ProviderRequestId` so a
//    provider-side failure or log line can be matched back to the exact
//    request that caused it.
// ---------------------------------------------------------------------------

use serde::{Deserialize, Serialize};

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::error::ProviderFailureCode;
use crate::tool::NamespacedName;
use crate::tool::{Generation, ToolCallId};

/// Which provider and model a request routes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoute {
    /// Provider identifier (e.g. the `llm-openai-provider` route name).
    pub provider: String,
    /// Model identifier within the provider.
    pub model: String,
}

/// One block of message content. Model-emitted tool calls keep their
/// arguments as the raw string the model produced; validation happens later,
/// at the executor boundary (§3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ContentBlock {
    /// A span of assistant or user text.
    Text {
        /// The text.
        text: String,
    },
    /// Provider reasoning trace. Optional data; not a recovery prerequisite.
    Reasoning {
        /// The reasoning text.
        text: String,
    },
    /// A model-issued tool call with raw (unvalidated) arguments.
    ToolCall {
        /// The provider's call id.
        id: ToolCallId,
        /// Tool name as the model sees it.
        name: String,
        /// Raw JSON-text arguments, complete only when the stream finished.
        arguments: String,
    },
}

/// Ordered content blocks of one message.
pub type ContentBlocks = Vec<ContentBlock>;

/// One message of the immutable request history (§3:
/// `immutable_messages`). The `developer` role is deliberately not adopted
/// from upstream; system assembly belongs to the `system-prompt` service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RequestMessage {
    /// System instruction text.
    System {
        /// The instruction.
        text: String,
    },
    /// User-supplied content.
    User {
        /// Content blocks.
        content: ContentBlocks,
    },
    /// Assistant history (from committed attempts only, §4).
    Assistant {
        /// Content blocks.
        content: ContentBlocks,
    },
    /// A settled tool result being replayed into the model context.
    ToolResult {
        /// The call being answered.
        call: ToolCallId,
        /// Result content blocks.
        content: ContentBlocks,
        /// Whether the result reports a failure.
        is_error: bool,
    },
}

/// A model-visible tool schema (§5: provider tool names are namespaced and
/// collision-free).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    /// Namespaced tool name.
    pub name: NamespacedName,
    /// Description shown to the model.
    pub description: String,
    /// JSON schema of the parameters, stored as-is.
    pub parameters: serde_json::Value,
}

/// The declared default request budget when a caller does not choose one.
/// Explicit by contract: zero is a violation (rejected, never substituted
/// silently).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// One immutable LLM request (contract §3). A completed response must derive
/// from the same network attempt; re-POSTing to "finish" a stream is a
/// protocol violation.
///
/// # Defaults
///
/// [`DEFAULT_TIMEOUT`] is the declared default budget. `timeout: 0` is an
/// EXPLICIT contract violation: it is rejected with
/// [`InvalidInput`](crate::error::Error::InvalidInput) naming the default —
/// never silently substituted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmRequest {
    /// Provider/model route.
    pub model_route: ModelRoute,
    /// Immutable committed history plus the current step's entries.
    pub messages: Vec<RequestMessage>,
    /// Tool schemas admitted for this step.
    pub tool_schemas: Vec<ToolSchema>,
    /// Frozen registration generation of the admitted tool set (§5).
    pub generation: Generation,
    /// Request budget.
    pub timeout: Duration,
    /// Correlation id for provider failures and logs.
    pub request_id: ProviderRequestId,
}

impl LlmRequest {
    /// Contract check: reject zero as the explicit violation it is,
    /// naming the declared default in the error.
    ///
    /// # Errors
    ///
    /// [`crate::error::Error::InvalidInput`] when `timeout` is zero.
    pub fn validate(&self) -> Result<(), crate::error::Error> {
        if self.timeout.is_zero() {
            return Err(crate::error::Error::InvalidInput {
                detail: crate::error::SafeString(format!(
                    "llm request timeout must be > 0 (declared default: {DEFAULT_TIMEOUT:?})"
                )),
            });
        }
        Ok(())
    }
}

/// One streamed chunk of a model attempt. `Finish` is the terminal frame.
/// # Examples
///
/// ```
/// use prax_contract::llm::{FinishReason, LlmChunk};
///
/// let stream = vec![
///     LlmChunk::TextDelta { index: 0, fragment: "Hel".to_owned() },
///     LlmChunk::TextDelta { index: 0, fragment: "lo".to_owned() },
///     LlmChunk::Finish { reason: FinishReason::Stop },
/// ];
/// let text: String = stream
///     .iter()
///     .filter_map(|chunk| match chunk {
///         LlmChunk::TextDelta { fragment, .. } => Some(fragment.clone()),
///         _ => None,
///     })
///     .collect();
/// assert_eq!(text, "Hello");
/// assert!(
///     matches!(stream.last(), Some(LlmChunk::Finish { .. })),
///     "finish is the terminal frame"
/// );
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LlmChunk {
    /// A fragment of assistant text for content block `index`.
    TextDelta {
        /// Block index the fragment belongs to.
        index: u32,
        /// The fragment.
        fragment: String,
    },
    /// A fragment of reasoning text (optional provider data).
    ReasoningDelta {
        /// Block index the fragment belongs to.
        index: u32,
        /// The fragment.
        fragment: String,
    },
    /// A fragment of one tool call's arguments.
    ToolCallDelta {
        /// The provider's call id.
        call_id: ToolCallId,
        /// Call index within the step.
        index: u32,
        /// The tool name, present at most once per call.
        name: Option<String>,
        /// Fragment of the raw arguments JSON text.
        arguments_fragment: String,
    },
    /// Reported token usage.
    Usage(TokenUsage),
    /// The terminal frame of the attempt.
    Finish {
        /// Why the attempt ended.
        reason: FinishReason,
    },
}

/// Why a model attempt ended (upstream `FinishReasonMap`: five kinds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FinishReason {
    /// The model stopped naturally.
    Stop,
    /// The model requested tool calls.
    ToolCalls,
    /// The token budget was exhausted.
    MaxTokens,
    /// The attempt was aborted mid-stream.
    Aborted {
        /// Provider failure details.
        failure: LlmFailure,
    },
    /// The attempt failed terminally.
    Error {
        /// Provider failure details.
        failure: LlmFailure,
    },
}

/// Token usage reported by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Input tokens.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Cache-hit input tokens, if reported.
    pub cache_read: Option<u64>,
    /// Cache-write tokens, if reported.
    pub cache_write: Option<u64>,
    /// Reasoning tokens, if reported.
    pub reasoning: Option<u64>,
}

/// Why a provider attempt failed, normalized so callers can act without
/// parsing provider strings. The agent loop uses `RateLimited`/`Quota` to
/// wait and retry the same step, and `ContextOverflow` to trigger
/// compaction instead of retrying blindly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FailureKind {
    /// Too many requests right now; waiting and retrying may succeed.
    RateLimited,
    /// The attempt's own budget expired (a connection that opened but
    /// produced nothing). Transient: retrying with a fresh attempt is
    /// safe — the previous attempt never delivered a byte.
    Timeout,
    /// Quota or billing exhausted; retrying needs an operator.
    Quota,
    /// The request no longer fits the context window.
    ContextOverflow,
    /// Authentication failed.
    Unauthorized,
    /// The provider rejected the request as invalid.
    InvalidRequest,
    /// Transport closed before the terminal frame.
    TransportClosed,
    /// The provider's stream violated the protocol deterministically —
    /// e.g. a tool-call fragment stream that never carried the function
    /// name or call id. Not transient: the transport delivered exactly
    /// what it had, and retrying the same request cannot repair the
    /// provider's output, so the retry policy must not treat this like
    /// a transport death. (Additive, fix-taxonomy: these violations used
    /// to wear `TransportClosed`, mislabeling a deterministic protocol
    /// fact as a transient transport failure.)
    Protocol,
    /// Anything else.
    Other,
}

/// A provider-side failure (contract §3: the provider normalizes errors; it
/// must fail explicitly for unsupported tool/stream/image fields).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmFailure {
    /// Client-safe message.
    pub message: crate::error::SafeString,
    /// Stable provider failure code.
    pub code: ProviderFailureCode,
    /// Normalized failure kind; the retry policy keys on this.
    pub kind: FailureKind,
    /// HTTP status, when the failure came from a transport response.
    pub status: Option<u16>,
    /// Provider request id for correlation.
    pub provider_request_id: Option<ProviderRequestId>,
    /// Server-suggested wait (from `Retry-After`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<std::time::Duration>,
}

impl std::fmt::Display for LlmFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "llm failure ({:?}): {}", self.kind, self.message)
    }
}

impl std::error::Error for LlmFailure {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_stream_round_trips_through_wire() {
        let chunks = vec![
            LlmChunk::ToolCallDelta {
                call_id: ToolCallId("call_1".to_owned()),
                index: 0,
                name: Some("tool-shell".to_owned()),
                arguments_fragment: "{\"cmd\":".to_owned(),
            },
            LlmChunk::ToolCallDelta {
                call_id: ToolCallId("call_1".to_owned()),
                index: 0,
                name: None,
                arguments_fragment: "\"ls\"}".to_owned(),
            },
            LlmChunk::Usage(TokenUsage {
                input: 10,
                output: 5,
                ..TokenUsage::default()
            }),
            LlmChunk::Finish {
                reason: FinishReason::ToolCalls,
            },
        ];
        let text = serde_json::to_string(&chunks).expect("serializes");
        let back: Vec<LlmChunk> = serde_json::from_str(&text).expect("deserializes");
        assert_eq!(back, chunks, "wire text was {text}");
    }

    #[test]
    fn zero_timeout_is_rejected_and_non_zero_passes() {
        let request = |timeout: std::time::Duration| LlmRequest {
            model_route: ModelRoute {
                provider: "glm".to_owned(),
                model: "glm-4.7".to_owned(),
            },
            messages: vec![RequestMessage::User {
                content: vec![ContentBlock::Text {
                    text: "ping".to_owned(),
                }],
            }],
            tool_schemas: vec![],
            generation: Generation(0),
            timeout,
            request_id: ProviderRequestId("test".to_owned()),
        };

        let error = request(Duration::ZERO)
            .validate()
            .expect_err("zero timeout is an explicit contract violation");
        assert!(
            matches!(error, crate::error::Error::InvalidInput { .. }),
            "got: {error:?}"
        );
        assert!(
            error.to_string().contains("120s"),
            "the error names the declared default: {error}"
        );
        assert!(
            request(Duration::from_secs(1)).validate().is_ok(),
            "a caller-chosen budget passes unchanged"
        );
    }
}

/// One finished model attempt: the complete content, why the model
/// stopped, the reported usage, and every raw chunk for live replay.
/// Lives HERE (contract) because [`ModelClient`] hands it across the
/// plugin boundary — the provider's streaming internals stay private.
#[derive(Debug, Clone, PartialEq)]
pub struct AssembledAttempt {
    /// Complete content blocks (text and whole tool calls).
    pub content: ContentBlocks,
    /// Why the model stopped.
    pub finish: FinishReason,
    /// Reported token usage, if any.
    pub usage: Option<TokenUsage>,
    /// All raw chunks, for live streaming replay.
    pub chunks: Vec<LlmChunk>,
}

/// The model seam: the agent loop never talks to a socket — it talks to
/// this, and ANY provider crate can implement it. Defined in the
/// contract so the loop depends on an interface, not on the `OpenAI`
/// provider plugin (audit V-03).
pub trait ModelClient: Send + Sync {
    /// One complete attempt (assembled); errors carry their kind so the
    /// run-keeper can wait-and-retry rate limits.
    fn complete<'a>(
        &'a self,
        request: &'a LlmRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>>;

    /// [`complete`](Self::complete) with a live per-chunk observer:
    /// every streamed chunk (`TextDelta` fragments included) passes
    /// through `on_chunk` as it arrives, before the attempt assembles.
    /// The default ignores the observer — scripted tests and any batch
    /// model need no streaming; a streaming provider overrides it so
    /// frontends can render tokens as they land.
    fn complete_with<'a>(
        &'a self,
        request: &'a LlmRequest,
        on_chunk: &'a (dyn Fn(&LlmChunk) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>> {
        let _ = on_chunk;
        self.complete(request)
    }
}

/// The publishable wrapper for a [`ModelClient`] under the
/// `prax/model-client` service slot (a trait object cannot carry the
/// cordis `Service::NAME`; this newtype does). A provider plugin
/// publishes it; the agent loop resolves it — the only coupling between
/// the loop and any provider is this contract type.
pub struct ModelClientService {
    /// The model seam implementation.
    pub model: std::sync::Arc<dyn ModelClient>,
    /// The route requests should carry (the provider resolves routes by
    /// NAME inside each request — the caller cannot invent one).
    pub route: ModelRoute,
}

impl std::fmt::Debug for ModelClientService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelClientService").finish_non_exhaustive()
    }
}

impl cordis_core::Service for ModelClientService {
    const NAME: &'static str = <crate::service::ModelClient as cordis_core::Service>::NAME;
}

/// Identity of one provider-side request, for correlation in failures and
/// logs (contract §3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ProviderRequestId(
    /// Opaque provider request id.
    pub String,
);
