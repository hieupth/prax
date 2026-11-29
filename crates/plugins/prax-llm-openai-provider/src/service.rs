//! The published Llm service: HTTP transport over the routes table.

use prax_contract::error::{Error, SafeString};
use prax_contract::llm::ProviderRequestId;
use prax_contract::llm::{
    DEFAULT_TIMEOUT, FailureKind, LlmChunk, LlmRequest, RequestMessage, ToolSchema,
};

use std::time::Duration;

use crate::client::{Attempt, StartFailure};
use crate::routes::Routes;

/// The Llm service (`prax/llm`): resolves a route, performs exactly one
/// POST per attempt, and streams parsed chunks.
pub struct LlmService {
    http: reqwest::Client,
    routes: Routes,
}

impl std::fmt::Debug for LlmService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmService")
            .field("routes", &self.routes.names())
            .finish_non_exhaustive()
    }
}

impl cordis_core::Service for LlmService {
    const NAME: &'static str = <prax_contract::service::Llm as cordis_core::Service>::NAME;
}

impl LlmService {
    /// Build the service over a routes table.
    ///
    /// # Errors
    ///
    /// Returns [`StartFailure`] only if the HTTP client cannot be built
    /// (a TLS backend problem).
    pub fn new(routes: Routes) -> Result<Self, StartFailure> {
        // Global ceiling: even a request that forgot its own timeout can
        // never hang the caller forever (per-request timeouts below are
        // the primary bound; this is the belt-and-braces).
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(15))
                .read_timeout(std::time::Duration::from_secs(180))
                .build()
                .map_err(|error| StartFailure {
                    kind: FailureKind::Other,
                    message: error.to_string(),
                    status: None,
                    retry_after: None,
                })?,
            routes,
        })
    }

    /// Begin one streaming attempt: a single POST whose response body is
    /// consumed through [`StreamingAttempt::next_chunk`].
    ///
    /// # Errors
    ///
    /// [`StartFailure`] when the route is unknown, the key environment
    /// variable is missing, or the endpoint answers with a non-2xx
    /// status (typed: 401 → `Unauthorized`, 429 → `RateLimited` with the
    /// `Retry-After` hint, context-length 400 → `ContextOverflow`).
    pub async fn stream(&self, request: LlmRequest) -> Result<StreamingAttempt, StartFailure> {
        let route = self
            .routes
            .resolve(&request.model_route.provider)
            .ok_or_else(|| StartFailure {
                kind: FailureKind::InvalidRequest,
                message: format!("no llm route named `{}`", request.model_route.provider),
                status: None,
                retry_after: None,
            })?;
        let key = std::env::var(&route.api_key_env).map_err(|_| StartFailure {
            kind: FailureKind::Unauthorized,
            message: format!("environment variable `{}` is not set", route.api_key_env),
            status: None,
            retry_after: None,
        })?;

        // Zero is an EXPLICIT contract violation (the declared default
        // lives in `prax_contract::llm::DEFAULT_TIMEOUT`): reject it
        // loudly instead of silently substituting.
        validate_request(&request).map_err(|error| StartFailure {
            kind: FailureKind::InvalidRequest,
            message: error.to_string(),
            status: None,
            retry_after: None,
        })?;
        let url = format!("{}/chat/completions", route.base_url);
        // The request's route IS the effective route: `model_route.model`
        // decides the wire model (a per-child route override — the `task`
        // tool's `model` argument — reaches every request). The route
        // table supplies the endpoint, the key, and the DEFAULT route a
        // caller that does not know better carries (see
        // `RouteConfig::model_route`); the fallback chain stamps its
        // model onto the request before the second attempt.
        let body = request_body(&request);
        let response = self
            .http
            .post(&url)
            .bearer_auth(key)
            // The attempt's own budget bounds the whole request — a
            // connection that opens but never responds fails within it
            // instead of hanging the caller (and the turn) forever.
            .timeout(request.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                // A request that produced NOTHING and timed out is a dead
                // connection, not a consumed attempt — named honestly as
                // Timeout; the run-keeper retries it.
                let kind = if error.is_timeout() {
                    FailureKind::Timeout
                } else {
                    FailureKind::TransportClosed
                };
                StartFailure {
                    kind,
                    message: error.to_string(),
                    status: None,
                    retry_after: None,
                }
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(start_failure_from_status(response, status.as_u16()).await);
        }

        let request_id = ProviderRequestId(format!("req-{}", uuid::Uuid::new_v4()));
        Ok(StreamingAttempt {
            response,
            attempt: Attempt::new(route.clone(), request_id),
            parser: crate::sse::SseParser::new(),
            pending: Vec::new(),
            done: false,
        })
    }
}

/// A live streaming attempt. Pull chunks until `Ok(None)`; the last chunk
/// before `None` is always `Finish` on a healthy stream.
pub struct StreamingAttempt {
    response: reqwest::Response,
    attempt: Attempt,
    parser: crate::sse::SseParser,
    pending: Vec<LlmChunk>,
    done: bool,
}

impl std::fmt::Debug for StreamingAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingAttempt")
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl StreamingAttempt {
    /// The next live chunk, or `None` when the stream ended.
    ///
    /// # Errors
    ///
    /// [`prax_contract::llm::LlmFailure`] with
    /// [`FailureKind::TransportClosed`] when the transport dies before
    /// the `[DONE]` terminal frame — the attempt must not be completed by
    /// re-POSTing.
    pub async fn next_chunk(&mut self) -> Result<Option<LlmChunk>, prax_contract::llm::LlmFailure> {
        loop {
            if let Some(chunk) = self.pending.pop() {
                if matches!(chunk, LlmChunk::Finish { .. }) {
                    self.done = true;
                }
                return Ok(Some(chunk));
            }
            if self.done {
                return Ok(None);
            }
            let bytes =
                self.response
                    .chunk()
                    .await
                    .map_err(|error| prax_contract::llm::LlmFailure {
                        message: prax_contract::error::SafeString(format!(
                            "transport closed before the terminal frame: {error}"
                        )),
                        code: prax_contract::error::ProviderFailureCode("transport".to_owned()),
                        kind: FailureKind::TransportClosed,
                        status: None,
                        provider_request_id: None,
                        retry_after: None,
                    })?;
            let Some(bytes) = bytes else {
                // Body ended without [DONE]: the provider's terminal frame
                // never arrived. Even a seen finish reason does not make
                // this a complete attempt.
                self.done = true;
                return Err(prax_contract::llm::LlmFailure {
                    message: prax_contract::error::SafeString(
                        "transport closed before the terminal frame".to_owned(),
                    ),
                    code: prax_contract::error::ProviderFailureCode("transport".to_owned()),
                    kind: FailureKind::TransportClosed,
                    status: None,
                    provider_request_id: None,
                    retry_after: None,
                });
            };
            let events = self.parser.feed(&bytes);
            self.pending = self.feed_events(events)?;
            self.pending.reverse();
        }
    }

    fn feed_events(
        &mut self,
        events: Vec<crate::sse::SseEvent>,
    ) -> Result<Vec<LlmChunk>, prax_contract::llm::LlmFailure> {
        let mut chunks = Vec::new();
        for event in events {
            // Every chunk the frame carries forwards — a frame with
            // content AND usage yields both.
            chunks.extend(self.attempt.feed_event(event)?);
        }
        Ok(chunks)
    }

    /// The mutable attempt (for assembly after the stream ends).
    pub fn attempt_mut(&mut self) -> &mut Attempt {
        &mut self.attempt
    }
}

/// Contract check on one request: reject zero as the explicit
/// violation it is, naming the declared default in the error.
///
/// # Errors
///
/// [`Error::InvalidInput`] when the request's `timeout` is zero.
fn validate_request(request: &LlmRequest) -> Result<(), Error> {
    if request.timeout.is_zero() {
        return Err(Error::InvalidInput {
            detail: SafeString(format!(
                "llm request timeout must be > 0 (declared default: {DEFAULT_TIMEOUT:?})"
            )),
        });
    }
    Ok(())
}

async fn start_failure_from_status(response: reqwest::Response, status: u16) -> StartFailure {
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let body = response.text().await.unwrap_or_default();
    let kind = match status {
        401 | 403 => FailureKind::Unauthorized,
        429 => FailureKind::RateLimited,
        400 | 413 if body.contains("context") || body.contains("maximum context") => {
            FailureKind::ContextOverflow
        }
        400 | 413 | 422 => FailureKind::InvalidRequest,
        _ if status >= 500 => FailureKind::Other,
        _ => FailureKind::InvalidRequest,
    };
    StartFailure {
        kind,
        message: format!("endpoint answered {status}: {}", truncate(&body, 200)),
        status: Some(status),
        retry_after,
    }
}

/// Cut `text` to at most `max` bytes. The cut backs up to the last
/// UTF-8 character boundary — a byte-offset slice would panic on a
/// multibyte character straddling it (an error body is arbitrary
/// provider bytes decoded as UTF-8, and the panic would kill the
/// turn instead of returning the typed failure).
fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn request_body(request: &LlmRequest) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = request
        .messages
        .iter()
        .map(wire_message)
        .filter(|message| !message.is_null())
        .collect();
    let tools: Vec<serde_json::Value> = request.tool_schemas.iter().map(wire_tool).collect();
    let mut body = serde_json::json!({
        "model": request.model_route.model.as_str(),
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !tools.is_empty() {
        body["tools"] = serde_json::Value::Array(tools);
    }
    body
}

fn wire_message(message: &RequestMessage) -> serde_json::Value {
    match message {
        RequestMessage::System { text } => {
            serde_json::json!({ "role": "system", "content": text })
        }
        RequestMessage::User { content } => serde_json::json!({
            "role": "user",
            "content": join_text(content),
        }),
        RequestMessage::Assistant { content } => assistant_wire_message(content),
        RequestMessage::ToolResult {
            call,
            content,
            is_error,
        } => {
            let mut text = join_text(content);
            // The OpenAI protocol has no error flag on a tool result: the
            // standard content field is the only contractual channel, so a
            // failed settlement is NAMED there. (No prax-private wire
            // field beside it: strict OpenAI-compatible gateways
            // reject unknown fields outright.)
            if *is_error {
                text = format!("error: {text}");
            }
            serde_json::json!({
                "role": "tool",
                "tool_call_id": call.0,
                "content": text,
            })
        }
        // Future contract roles are dropped from the wire request rather
        // than guessed at (null entries are filtered above).
        _ => serde_json::Value::Null,
    }
}

/// Assistant history on the wire: text plus every tool call the model
/// made. A following `role:"tool"` message answers an id declared HERE —
/// emitting the calls is what turns a multi-step tool turn into a legal
/// OpenAI-compatible request instead of a stream of orphan tool results
/// (strict backends reject an undeclared `tool_call_id` outright).
fn assistant_wire_message(content: &[prax_contract::llm::ContentBlock]) -> serde_json::Value {
    let tool_calls: Vec<serde_json::Value> = content
        .iter()
        .filter_map(|block| match block {
            prax_contract::llm::ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => Some(serde_json::json!({
                "id": id.0,
                "type": "function",
                "function": { "name": name, "arguments": arguments },
            })),
            _ => None,
        })
        .collect();
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": join_text(content),
    });
    if !tool_calls.is_empty() {
        message["tool_calls"] = serde_json::Value::Array(tool_calls);
    }
    message
}

fn join_text(blocks: &[prax_contract::llm::ContentBlock]) -> String {
    let mut text = String::new();
    for block in blocks {
        if let prax_contract::llm::ContentBlock::Text { text: part } = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    text
}

fn wire_tool(schema: &ToolSchema) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": schema.name.to_string(),
            "description": schema.description,
            "parameters": schema.parameters,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_contract::llm::{ContentBlock, ModelRoute};
    use prax_contract::tool::{Generation, ToolCallId};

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

        let error = validate_request(&request(Duration::ZERO))
            .expect_err("zero timeout is an explicit contract violation");
        assert!(
            matches!(error, Error::InvalidInput { .. }),
            "got: {error:?}"
        );
        assert!(
            error.to_string().contains("120s"),
            "the error names the declared default: {error}"
        );
        assert!(
            validate_request(&request(Duration::from_secs(1))).is_ok(),
            "a caller-chosen budget passes unchanged"
        );
    }

    fn request_with(messages: Vec<RequestMessage>) -> LlmRequest {
        LlmRequest {
            model_route: ModelRoute {
                provider: "mock".to_owned(),
                model: "mock-model".to_owned(),
            },
            messages,
            tool_schemas: vec![],
            generation: Generation(0),
            timeout: std::time::Duration::from_secs(30),
            request_id: ProviderRequestId("test".to_owned()),
        }
    }

    #[test]
    fn assistant_declares_its_tool_calls_before_the_tool_results() {
        let request = request_with(vec![
            RequestMessage::User {
                content: vec![ContentBlock::Text {
                    text: "write it".to_owned(),
                }],
            },
            RequestMessage::Assistant {
                content: vec![ContentBlock::ToolCall {
                    id: ToolCallId("call-1".to_owned()),
                    name: "builtin/write".to_owned(),
                    arguments: "{\"path\":\"a.txt\"}".to_owned(),
                }],
            },
            RequestMessage::ToolResult {
                call: ToolCallId("call-1".to_owned()),
                content: vec![ContentBlock::Text {
                    text: "wrote a.txt".to_owned(),
                }],
                is_error: false,
            },
        ]);
        let body = request_body(&request);
        let messages = body["messages"].as_array().expect("messages");
        let assistant = &messages[1];
        assert_eq!(assistant["role"], "assistant");
        let calls = assistant["tool_calls"]
            .as_array()
            .expect("assistant tool_calls must be declared on the wire");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call-1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "builtin/write");
        assert_eq!(calls[0]["function"]["arguments"], "{\"path\":\"a.txt\"}");
        let result = &messages[2];
        assert_eq!(result["role"], "tool");
        assert_eq!(
            result["tool_call_id"], "call-1",
            "the result answers the declared id"
        );
    }

    #[test]
    fn assistant_text_only_history_stays_free_of_tool_call_fields() {
        let message = RequestMessage::Assistant {
            content: vec![
                ContentBlock::Reasoning {
                    text: "thinking".to_owned(),
                },
                ContentBlock::Text {
                    text: "the answer".to_owned(),
                },
            ],
        };
        let assistant = wire_message(&message);
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["content"], "the answer");
        assert!(assistant.get("tool_calls").is_none());
    }

    #[test]
    fn tool_result_wire_ships_only_standard_fields_and_names_errors_in_content() {
        let request = request_with(vec![RequestMessage::ToolResult {
            call: ToolCallId("call-9".to_owned()),
            content: vec![ContentBlock::Text {
                text: "exit: 128".to_owned(),
            }],
            is_error: true,
        }]);
        let tool = &request_body(&request)["messages"][0];
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_call_id"], "call-9");
        assert_eq!(
            tool["content"], "error: exit: 128",
            "the failure is named in the standard content field"
        );
        assert!(
            tool.get("prax_is_error").is_none(),
            "prax-private wire fields must not ship (strict gateways reject them)"
        );

        let ok = request_with(vec![RequestMessage::ToolResult {
            call: ToolCallId("call-9".to_owned()),
            content: vec![ContentBlock::Text {
                text: "done".to_owned(),
            }],
            is_error: false,
        }]);
        let tool = &request_body(&ok)["messages"][0];
        assert_eq!(tool["content"], "done", "success carries no error marker");
        assert!(tool.get("prax_is_error").is_none());
    }

    /// An HTTP error body is arbitrary provider text decoded as UTF-8;
    /// truncation used to slice at a fixed BYTE offset, which panics on
    /// a multibyte character straddling the cut — killing the turn
    /// instead of returning the typed failure. The cut must land on a
    /// character boundary for every offset.
    #[test]
    fn truncate_cuts_on_char_boundaries_not_bytes() {
        // 'é' is two bytes: a byte-offset cut at 1 lands inside it, and
        // "héllo…" cut at 3 bytes lands right after the 'é'.
        assert_eq!(truncate("ééé", 1), "…");
        assert_eq!(truncate("héllo wörld", 3), "hé…");
        // '🦀' is four bytes: cuts at 5 and 2 both back up to a boundary.
        assert_eq!(truncate("🦀🦀🦀", 5), "🦀…");
        assert_eq!(truncate("🦀🦀🦀", 2), "…");
        // Text under the bound passes through untouched.
        assert_eq!(truncate("héllo", 64), "héllo");
        assert_eq!(truncate("", 8), "");
    }

    /// The wire model is the REQUEST's `model_route.model` — never a
    /// side parameter: the route table's configured model is only the
    /// default a caller carries when it does not know better (fx3 — the
    /// provider used to ship the table's model and silently drop a
    /// per-child route override).
    #[test]
    fn the_wire_model_is_the_request_s_model() {
        let mut request = request_with(vec![RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: "hi".to_owned(),
            }],
        }]);
        request.model_route.model = "child-cheap".to_owned();
        assert_eq!(request_body(&request)["model"], "child-cheap");
    }

    /// Prompt caching: OpenAI-compatible prefix caching is IMPLICIT —
    /// the provider ships no explicit cache-marker field (strict
    /// gateways reject unknown fields outright), so the whole contract is
    /// that consecutive requests of one turn share a byte-identical wire
    /// prefix up to the newest entry. The provider's half of that
    /// contract: messages travel in the given order (the loop's system
    /// prompt first — identity, workspace instructions, and the skill
    /// catalogue all live INSIDE that one system text), the newest
    /// history entries only ever APPEND, and the serialization is
    /// deterministic (key-sorted, no volatile field on the wire — the
    /// request id never leaves this process). Pinned here on the real
    /// two-step shape: system + first user turn, then the same prefix
    /// plus the assistant's tool call, its result, and nothing else
    /// moved.
    #[test]
    fn consecutive_requests_share_a_byte_identical_prefix_up_to_the_newest_entry() {
        let first_step = request_with(vec![
            RequestMessage::System {
                text: "system prompt: identity, instructions, skills".to_owned(),
            },
            RequestMessage::User {
                content: vec![ContentBlock::Text {
                    text: "hello".to_owned(),
                }],
            },
        ]);
        let second_step = request_with(vec![
            RequestMessage::System {
                text: "system prompt: identity, instructions, skills".to_owned(),
            },
            RequestMessage::User {
                content: vec![ContentBlock::Text {
                    text: "hello".to_owned(),
                }],
            },
            RequestMessage::Assistant {
                content: vec![ContentBlock::ToolCall {
                    id: ToolCallId("call-1".to_owned()),
                    name: "builtin/write".to_owned(),
                    arguments: "{\"path\":\"a.txt\"}".to_owned(),
                }],
            },
            RequestMessage::ToolResult {
                call: ToolCallId("call-1".to_owned()),
                content: vec![ContentBlock::Text {
                    text: "wrote a.txt".to_owned(),
                }],
                is_error: false,
            },
        ]);

        let first = request_body(&first_step);
        let second = request_body(&second_step);
        let first_messages = first["messages"].as_array().expect("messages");
        let second_messages = second["messages"].as_array().expect("messages");

        // The provider preserves the caller's order: the system prompt is
        // message 0 in every request — the prefix caching rides on it.
        assert_eq!(first_messages[0]["role"], "system");
        assert_eq!(second_messages[0]["role"], "system");

        // Byte-identical prefix: everything of the first request's
        // message array reappears unchanged at the head of the second
        // request's, and only APPENDED entries differ.
        let prefix = serde_json::to_vec(first_messages).expect("serializes");
        let head_of_second =
            serde_json::to_vec(&second_messages[..first_messages.len()]).expect("serializes");
        assert_eq!(
            prefix, head_of_second,
            "the shared history must serialize to the same bytes"
        );
        assert_eq!(second_messages.len(), first_messages.len() + 2);
    }
}
