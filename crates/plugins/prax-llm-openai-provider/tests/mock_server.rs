//! Streaming-provider tests against a scripted local SSE server — no
//! network, no flakiness, exact wire bytes.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use cordis_core::Plugin as _;
use prax_contract::llm::ProviderRequestId;
use prax_contract::llm::{
    ContentBlock, FailureKind, FinishReason, LlmChunk, LlmRequest, ModelRoute, RequestMessage,
};
use prax_contract::tool::Generation;
use prax_llm_openai_provider::client::StartFailure;
use prax_llm_openai_provider::routes::{Flavor, RouteConfig, Routes};
use prax_llm_openai_provider::service::LlmService;

/// A one-shot HTTP server: answers every connection with the same status
/// line, headers, and body, and counts requests.
async fn spawn_server(status: &str, headers: &str, body: &str) -> (SocketAddr, Arc<AtomicUsize>) {
    let (addr, count, _bodies) = spawn_server_capturing(status, headers, body).await;
    (addr, count)
}

/// The same one-shot server, also recording every request body it drained
/// — for assertions on the exact wire bytes the provider sent.
async fn spawn_server_capturing(
    status: &str,
    headers: &str,
    body: &str,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    let count = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let status = status.to_owned();
    let headers = headers.to_owned();
    let body = body.to_owned();
    let counter = Arc::clone(&count);
    let captured = Arc::clone(&bodies);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let status = status.clone();
            let headers = headers.clone();
            let body = body.clone();
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                // Drain the request (headers + body) so the client is not
                // racing a closed socket, then answer and close.
                let drained = drain_request(&mut socket).await;
                captured
                    .lock()
                    .expect("bodies")
                    .push(body_of(&drained).to_owned());
                let response = format!("{status}\r\n{headers}\r\n\r\n{body}");
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, count, bodies)
}

/// A model-routing server: every POST is answered by the MODEL it
/// carries — `answers` maps a model id to its scripted
/// (status, headers, body) — and each served model id is recorded in
/// order. The fallback chain's derived fallback route shares the
/// primary ENDPOINT by design (same `base_url`), so the model id is the
/// only wire-observable the two routes differ in; per-model answers are
/// how the tests tell the routes apart.
async fn spawn_model_router(
    answers: Vec<(&'static str, &'static str, &'static str, &'static str)>,
) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    let served = Arc::new(std::sync::Mutex::new(Vec::new()));
    let served_for_task = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let served = Arc::clone(&served_for_task);
            let answers = answers.clone();
            tokio::spawn(async move {
                let drained = drain_request(&mut socket).await;
                let model = serde_json::from_str::<serde_json::Value>(body_of(&drained))
                    .ok()
                    .and_then(|value| {
                        value
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                served.lock().expect("served").push(model.clone());
                let scripted = answers
                    .iter()
                    .find(|(answered, ..)| *answered == model.as_str())
                    .unwrap_or_else(|| answers.first().expect("a non-empty answer table"));
                let (_, status, headers, body) = *scripted;
                let response = format!("{status}\r\n{headers}\r\n\r\n{body}");
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, served)
}

/// Drain one HTTP request (headers + body) off the socket: the shared
/// read half of the scripted servers.
async fn drain_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = vec![0_u8; 65_536];
    let mut read = 0;
    while read < request.len() {
        match socket.read(&mut request[read..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                read += n;
                let head = &request[..read];
                let header_end = head.windows(4).position(|w| w == b"\r\n\r\n");
                if let Some(end) = header_end {
                    let head_text = String::from_utf8_lossy(&head[..end]);
                    if let Some(length) = head_text
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                    {
                        if read >= end + 4 + length {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }
    request.truncate(read);
    request
}

/// The request body text from drained raw request bytes (empty when the
/// request never carried one).
fn body_of(request: &[u8]) -> &str {
    let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
        return "";
    };
    std::str::from_utf8(&request[end + 4..]).unwrap_or("")
}

fn service_for(addr: SocketAddr, env: &str) -> LlmService {
    // SAFETY: tests serialize on the per-test runtime; no other thread
    // reads the environment concurrently.
    unsafe { std::env::set_var(env, "test-key") };
    LlmService::new(Routes::new(vec![RouteConfig {
        name: "mock".to_owned(),
        base_url: format!("http://{addr}"),
        api_key_env: env.to_owned(),
        model: "mock-model".to_owned(),
        flavor: Flavor::OpenAi,
    }]))
    .expect("builds")
}

fn request() -> LlmRequest {
    LlmRequest {
        model_route: ModelRoute {
            provider: "mock".to_owned(),
            model: "mock-model".to_owned(),
        },
        messages: vec![RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: "hello".to_owned(),
            }],
        }],
        tool_schemas: vec![],
        generation: Generation(0),
        timeout: std::time::Duration::from_secs(5),
        request_id: ProviderRequestId("test".to_owned()),
    }
}

async fn collect(service: &LlmService) -> (Vec<LlmChunk>, Result<(), String>) {
    let mut stream = service.stream(request()).await.expect("starts");
    let mut chunks = Vec::new();
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => chunks.push(chunk),
            Ok(None) => return (chunks, Ok(())),
            Err(failure) => return (chunks, Err(failure.message.to_string())),
        }
    }
}

#[tokio::test]
async fn happy_text_stream_assembles() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, requests) =
        spawn_server("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_1");
    let (chunks, outcome) = collect(&service).await;
    assert_eq!(outcome, Ok(()), "healthy stream ends cleanly");
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "exactly one POST per attempt"
    );
    assert!(matches!(
        chunks.last(),
        Some(LlmChunk::Finish {
            reason: FinishReason::Stop
        })
    ));
    let mut stream = service.stream(request()).await.expect("starts");
    while stream.next_chunk().await.expect("chunks").is_some() {}
    let assembled = stream.attempt_mut().assemble().expect("assembles");
    assert_eq!(
        assembled.content,
        vec![ContentBlock::Text {
            text: "Hello".to_owned()
        }]
    );
    assert_eq!(
        assembled.usage.map(|usage| (usage.input, usage.output)),
        Some((5, 2)),
        "usage parsed from the final frame"
    );
}

#[tokio::test]
async fn tool_call_fragments_assemble_into_valid_json() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"tool-shell/bash\",\"arguments\":\"{\\\"cmd\\\"\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"ls\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, _requests) =
        spawn_server("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_2");
    let mut stream = service.stream(request()).await.expect("starts");
    while stream.next_chunk().await.expect("chunks").is_some() {}
    let assembled = stream.attempt_mut().assemble().expect("assembles");
    assert!(matches!(assembled.finish, FinishReason::ToolCalls));
    let ContentBlock::ToolCall {
        id,
        name,
        arguments,
    } = &assembled.content[0]
    else {
        panic!("expected a tool call block, got {:?}", assembled.content);
    };
    assert_eq!(id.0, "call_1");
    assert_eq!(name, "tool-shell/bash");
    assert_eq!(arguments, "{\"cmd\":\"ls\"}");
}

#[tokio::test]
async fn transport_close_without_done_is_typed_failure() {
    // A finish_reason is present, but [DONE] never arrives and the
    // connection closes: not a complete attempt.
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"stop\"}]}\n\n";
    let (addr, _requests) =
        spawn_server("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_3");
    let (chunks, outcome) = collect(&service).await;
    assert_eq!(
        outcome,
        Err("transport closed before the terminal frame".to_owned()),
        "missing [DONE] must fail typed"
    );
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, LlmChunk::Finish { .. })),
        "no Finish may be fabricated from a truncated stream"
    );
}

#[tokio::test]
async fn rate_limit_maps_with_retry_after() {
    let (addr, _requests) = spawn_server(
        "HTTP/1.1 429 Too Many Requests",
        "retry-after: 7\ncontent-type: application/json",
        "{\"error\":\"slow down\"}",
    )
    .await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_4");
    let failure = service.stream(request()).await.expect_err("429 refuses");
    assert_eq!(failure.kind, FailureKind::RateLimited);
    assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(7)));
}

#[tokio::test]
async fn context_overflow_is_recognized() {
    let (addr, _requests) = spawn_server(
        "HTTP/1.1 400 Bad Request",
        "content-type: application/json",
        "{\"error\":{\"message\":\"This model's maximum context length is 4096 tokens\"}}",
    )
    .await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_5");
    let failure = service.stream(request()).await.expect_err("400 refuses");
    assert_eq!(failure.kind, FailureKind::ContextOverflow);
}

#[tokio::test]
async fn missing_route_and_missing_key_are_start_failures() {
    let service = LlmService::new(Routes::new(vec![])).expect("builds");
    let failure = service.stream(request()).await.expect_err("unknown route");
    assert_eq!(failure.kind, FailureKind::InvalidRequest);

    let (addr, _requests) = spawn_server(
        "HTTP/1.1 200 OK",
        "content-type: text/event-stream",
        "data: [DONE]\n\n",
    )
    .await;
    // SAFETY: same single-threaded test context as above.
    unsafe { std::env::remove_var("PRAX_TEST_LLM_KEY_MISSING") };
    let service = LlmService::new(Routes::new(vec![RouteConfig {
        name: "mock".to_owned(),
        base_url: format!("http://{addr}"),
        api_key_env: "PRAX_TEST_LLM_KEY_MISSING".to_owned(),
        model: "m".to_owned(),
        flavor: Flavor::OpenAi,
    }]))
    .expect("builds");
    let failure: StartFailure = service.stream(request()).await.expect_err("no key");
    assert_eq!(failure.kind, FailureKind::Unauthorized);
}

#[tokio::test]
#[ignore = "live endpoint: run with PRAX_LIVE=1 and GLM_API_KEY set"]
async fn live_glm_roundtrip() {
    if std::env::var("PRAX_LIVE").is_err() {
        return;
    }
    let service = LlmService::new(Routes::glm_default()).expect("builds");
    let request = LlmRequest {
        model_route: ModelRoute {
            provider: "glm".to_owned(),
            model: "glm-4.7".to_owned(),
        },
        messages: vec![RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: "Reply with the single word: pong".to_owned(),
            }],
        }],
        tool_schemas: vec![],
        generation: Generation(0),
        timeout: std::time::Duration::from_secs(60),
        request_id: ProviderRequestId("live-test".to_owned()),
    };
    let mut stream = service.stream(request).await.expect("starts against GLM");
    let mut text = String::new();
    while let Some(chunk) = stream.next_chunk().await.expect("streams") {
        if let LlmChunk::TextDelta { fragment, .. } = chunk {
            text.push_str(&fragment);
        }
    }
    assert!(!text.is_empty(), "GLM answered something: {text:?}");
}

#[tokio::test]
async fn multi_step_tool_history_is_a_legal_openai_request() {
    // The critical wire contract: an assistant turn that made tool calls
    // must declare those calls (id/type/function) on the wire BEFORE the
    // role:"tool" results that answer them, and tool messages must carry
    // only standard OpenAI fields. Dropping the calls made every result an
    // orphan (undeclared tool_call_id) — strict backends reject the whole
    // request mid-task.
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, _requests, bodies) =
        spawn_server_capturing("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_6");
    let mut request = request();
    request.messages = vec![
        RequestMessage::User {
            content: vec![ContentBlock::Text {
                text: "write it".to_owned(),
            }],
        },
        RequestMessage::Assistant {
            content: vec![ContentBlock::ToolCall {
                id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                name: "builtin/write".to_owned(),
                arguments: "{\"path\":\"a.txt\"}".to_owned(),
            }],
        },
        RequestMessage::ToolResult {
            call: prax_contract::tool::ToolCallId("call-1".to_owned()),
            content: vec![ContentBlock::Text {
                text: "wrote a.txt".to_owned(),
            }],
            is_error: false,
        },
    ];
    let mut stream = service.stream(request).await.expect("starts");
    while stream.next_chunk().await.expect("chunks").is_some() {}

    let captured = bodies.lock().expect("bodies");
    let wire: serde_json::Value = serde_json::from_str(
        captured
            .first()
            .map(String::as_str)
            .expect("the POST body was captured"),
    )
    .expect("the body is JSON");
    let messages = wire["messages"].as_array().expect("messages");
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message on the wire");
    let calls = assistant["tool_calls"]
        .as_array()
        .expect("the assistant must declare its tool_calls on the wire");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], "call-1");
    assert_eq!(calls[0]["type"], "function");
    assert_eq!(calls[0]["function"]["name"], "builtin/write");
    assert_eq!(calls[0]["function"]["arguments"], "{\"path\":\"a.txt\"}");
    let tool = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool result on the wire");
    assert_eq!(
        tool["tool_call_id"], "call-1",
        "the result answers the declared call id"
    );
    assert!(
        tool.get("prax_is_error").is_none(),
        "no prax-private fields on the wire"
    );
}

#[tokio::test]
async fn hung_connection_times_out_as_timeout_kind() {
    // A listener that accepts but NEVER responds: the request must fail
    // within its own timeout (not hang forever), classified retryable so
    // the run-keeper can try again.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            // Hold the socket open, send nothing, never close.
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                drop(socket);
            });
        }
    });
    // SAFETY: single-threaded test context, no concurrent env readers.
    unsafe { std::env::set_var("PRAX_TEST_LLM_KEY_HANG", "test-key") };
    let service = LlmService::new(Routes::new(vec![RouteConfig {
        name: "mock".to_owned(),
        base_url: format!("http://{addr}"),
        api_key_env: "PRAX_TEST_LLM_KEY_HANG".to_owned(),
        model: "m".to_owned(),
        flavor: Flavor::OpenAi,
    }]))
    .expect("builds");

    let started = std::time::Instant::now();
    let failure = service
        .stream(LlmRequest {
            timeout: std::time::Duration::from_secs(1),
            ..request()
        })
        .await
        .expect_err("hung endpoint must time out");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "must fail within the request timeout, took {:?}",
        started.elapsed()
    );
    assert_eq!(
        failure.kind,
        FailureKind::Timeout,
        "named honestly; run-keeper retries it"
    );
}

#[tokio::test]
async fn zero_timeout_is_an_explicit_contract_violation() {
    // Zero is rejected loudly, naming the declared default — never
    // silently substituted, never left to hang.
    // SAFETY: single-threaded test context, no concurrent env readers.
    unsafe { std::env::set_var("PRAX_TEST_LLM_KEY_ZERO", "test-key") };
    let service = LlmService::new(Routes::new(vec![RouteConfig {
        name: "mock".to_owned(),
        base_url: "http://127.0.0.1:1".to_owned(), // never reached
        api_key_env: "PRAX_TEST_LLM_KEY_ZERO".to_owned(),
        model: "m".to_owned(),
        flavor: Flavor::OpenAi,
    }]))
    .expect("builds");

    let started = std::time::Instant::now();
    let failure = service
        .stream(LlmRequest {
            timeout: std::time::Duration::ZERO, // explicit violation
            ..request()
        })
        .await
        .expect_err("zero timeout must refuse");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "the refusal is immediate, took {:?}",
        started.elapsed()
    );
    assert_eq!(failure.kind, FailureKind::InvalidRequest);
    assert!(
        failure.message.contains("120s"),
        "the error names the declared default: {}",
        failure.message
    );
}

// ---------------------------------------------------------------------------
// Fallback model chain (P2): the plugin's published model seam retries ONCE
// through the fallback route when the primary route fails fatally (auth /
// unknown model — kinds a same-route retry can never repair). Everything
// else keeps the run-keeper's own semantics; no fallback configured is
// today's behavior.
// ---------------------------------------------------------------------------

/// The plugin prepared and applied over a fresh context: the resolved
/// `prax/model-client` slot is the test's client under test.
async fn applied_plugin_model(
    plugin: prax_llm_openai_provider::LlmPlugin,
) -> std::sync::Arc<prax_contract::llm::ModelClientService> {
    let input = plugin.prepare(()).expect("plugin prepares");
    let ctx = cordis_core::Context::new();
    plugin
        .apply(ctx.clone(), &input)
        .await
        .expect("plugin applies");
    ctx.try_service::<prax_contract::llm::ModelClientService>()
        .expect("the model slot is published")
}

fn plugin_for(
    primary: SocketAddr,
    fallback: Option<String>,
    env: &str,
) -> prax_llm_openai_provider::LlmPlugin {
    // SAFETY: each test serializes on its own runtime; no other thread
    // reads this test's environment variable concurrently.
    unsafe { std::env::set_var(env, "test-key") };
    let plugin = prax_llm_openai_provider::LlmPlugin::new(Routes::new(vec![RouteConfig {
        name: "mock".to_owned(),
        base_url: format!("http://{primary}"),
        api_key_env: env.to_owned(),
        model: "mock-model".to_owned(),
        flavor: Flavor::OpenAi,
    }]));
    match fallback {
        Some(model) => plugin.with_fallback_model(model),
        None => plugin,
    }
}

const HAPPY_STREAM: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"from the fallback\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

const PRIMARY_STREAM: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"from the primary\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

const NOT_FOUND_MODEL: (&str, &str, &str, &str) = (
    "mock-model",
    "HTTP/1.1 404 Not Found",
    "content-type: application/json",
    "{\"error\":{\"message\":\"model mock-model does not exist\"}}",
);

const UNAUTHORIZED: (&str, &str, &str, &str) = (
    "mock-fallback",
    "HTTP/1.1 401 Unauthorized",
    "content-type: application/json",
    "{\"error\":\"bad key\"}",
);

#[tokio::test]
async fn fatal_primary_failure_retries_once_through_the_fallback_model() {
    // RED (pd3): the wrapper did not exist — a 404-model death was final.
    let (endpoint, served) = spawn_model_router(vec![
        NOT_FOUND_MODEL,
        (
            "mock-fallback",
            "HTTP/1.1 200 OK",
            "content-type: text/event-stream",
            HAPPY_STREAM,
        ),
    ])
    .await;
    let plugin = plugin_for(
        endpoint,
        Some("mock-fallback".to_owned()),
        "PRAX_TEST_LLM_KEY_FB1",
    );
    let slot = applied_plugin_model(plugin).await;

    // The composition publishes under the SAME slot: the resolved model
    // completes the request the primary refused.
    let attempt = prax_contract::llm::ModelClient::complete(slot.model.as_ref(), &request())
        .await
        .expect("the fallback route completes the turn");
    assert_eq!(
        attempt.content,
        vec![ContentBlock::Text {
            text: "from the fallback".to_owned()
        }]
    );
    assert_eq!(
        served.lock().expect("served").as_slice(),
        ["mock-model", "mock-fallback"],
        "the primary attempt runs once, then the fallback retries ONCE with ITS model"
    );
}

#[tokio::test]
async fn retryable_primary_failure_never_reaches_the_fallback() {
    // Rate limits wait and retry on the SAME route (the run-keeper's
    // job); a model swap must not fire for them.
    let (endpoint, served) = spawn_model_router(vec![
        (
            "mock-model",
            "HTTP/1.1 429 Too Many Requests",
            "content-type: application/json",
            "{\"error\":\"slow down\"}",
        ),
        (
            "mock-fallback",
            "HTTP/1.1 200 OK",
            "content-type: text/event-stream",
            HAPPY_STREAM,
        ),
    ])
    .await;
    let plugin = plugin_for(
        endpoint,
        Some("mock-fallback".to_owned()),
        "PRAX_TEST_LLM_KEY_FB2",
    );
    let slot = applied_plugin_model(plugin).await;

    let failure = prax_contract::llm::ModelClient::complete(slot.model.as_ref(), &request())
        .await
        .expect_err("429 still refuses");
    assert_eq!(
        failure.kind,
        FailureKind::RateLimited,
        "the retryable failure surfaces unchanged for the run-keeper"
    );
    assert_eq!(
        served.lock().expect("served").as_slice(),
        ["mock-model"],
        "a retryable failure never spends the fallback"
    );
}

#[tokio::test]
async fn healthy_primary_never_touches_the_fallback() {
    let (endpoint, served) = spawn_model_router(vec![
        (
            "mock-model",
            "HTTP/1.1 200 OK",
            "content-type: text/event-stream",
            PRIMARY_STREAM,
        ),
        (
            "mock-fallback",
            "HTTP/1.1 200 OK",
            "content-type: text/event-stream",
            HAPPY_STREAM,
        ),
    ])
    .await;
    let plugin = plugin_for(
        endpoint,
        Some("mock-fallback".to_owned()),
        "PRAX_TEST_LLM_KEY_FB3",
    );
    let slot = applied_plugin_model(plugin).await;

    let attempt = prax_contract::llm::ModelClient::complete(slot.model.as_ref(), &request())
        .await
        .expect("the primary completes");
    assert_eq!(
        attempt.content,
        vec![ContentBlock::Text {
            text: "from the primary".to_owned()
        }]
    );
    assert_eq!(
        served.lock().expect("served").as_slice(),
        ["mock-model"],
        "a healthy primary spends no fallback POST"
    );
}

#[tokio::test]
async fn double_fatal_failure_surfaces_the_fallbacks_failure() {
    // The fallback attempt is the LAST attempt: when it too fails
    // fatally, its failure surfaces (naming the primary cause), and no
    // further route is tried.
    let (endpoint, served) = spawn_model_router(vec![NOT_FOUND_MODEL, UNAUTHORIZED]).await;
    let plugin = plugin_for(
        endpoint,
        Some("mock-fallback".to_owned()),
        "PRAX_TEST_LLM_KEY_FB4",
    );
    let slot = applied_plugin_model(plugin).await;

    let failure = prax_contract::llm::ModelClient::complete(slot.model.as_ref(), &request())
        .await
        .expect_err("both routes refuse");
    assert_eq!(
        failure.kind,
        FailureKind::Unauthorized,
        "the LAST attempt's kind is the surfaced kind"
    );
    assert!(
        failure
            .message
            .to_string()
            .contains("model mock-model does not exist"),
        "the surfaced failure names the primary cause too: {}",
        failure.message
    );
    assert_eq!(
        served.lock().expect("served").as_slice(),
        ["mock-model", "mock-fallback"],
        "exactly one attempt per route"
    );
}

#[tokio::test]
async fn no_fallback_configured_keeps_todays_single_route_behavior() {
    // RED (pd3): pins the today behavior the fallback must not change —
    // a plain plugin publishes the bare streaming client, and a fatal
    // primary failure is final.
    let (endpoint, served) = spawn_model_router(vec![NOT_FOUND_MODEL]).await;
    let plugin = plugin_for(endpoint, None, "PRAX_TEST_LLM_KEY_FB5");
    let slot = applied_plugin_model(plugin).await;

    let failure = prax_contract::llm::ModelClient::complete(slot.model.as_ref(), &request())
        .await
        .expect_err("the fatal failure is final without a fallback");
    assert_eq!(failure.kind, FailureKind::InvalidRequest);
    assert_eq!(
        served.lock().expect("served").as_slice(),
        ["mock-model"],
        "no fallback configured: no second model is ever tried"
    );
}

#[tokio::test]
async fn frame_with_content_and_usage_keeps_both_chunks() {
    // Some backends fold usage into the LAST content frame instead of
    // sending a separate usage-only frame. That frame carries TWO live
    // chunks — the final text fragment AND the usage — and the live
    // stream must forward BOTH: the model-visible stream lost the final
    // text fragment when one frame had a single out slot.
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"final fragment\"},",
        "\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":14}}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, _requests) =
        spawn_server("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_7");
    let (chunks, outcome) = collect(&service).await;
    assert_eq!(outcome, Ok(()), "healthy stream ends cleanly");
    let fragments: Vec<&str> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            LlmChunk::TextDelta { fragment, .. } => Some(fragment.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        fragments,
        vec!["final fragment"],
        "the frame's text fragment is forwarded live, got chunks {chunks:?}"
    );
    assert!(
        chunks
            .iter()
            .any(|chunk| matches!(chunk, LlmChunk::Usage(_))),
        "the same frame's usage is forwarded too, got chunks {chunks:?}"
    );
}

#[tokio::test]
async fn the_request_s_route_decides_the_wire_model() {
    // RED (fx3): the provider shipped the ROUTE TABLE's model and
    // ignored `model_route.model` on the request — a per-child route
    // override (the `task` tool's `model` argument) reached the service
    // and was silently dropped: a no-op the caller believed had
    // happened. The request's route IS the effective route (the
    // contract types `ModelRoute` as "which provider and model a
    // request routes to"), so the wire body must carry ITS model.
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (addr, _requests, bodies) =
        spawn_server_capturing("HTTP/1.1 200 OK", "content-type: text/event-stream", body).await;
    // `service_for` configures the route table with `mock-model`; the
    // request says `child-cheap` — the divergence IS the finding.
    let service = service_for(addr, "PRAX_TEST_LLM_KEY_MODEL");
    let mut request = request();
    request.model_route.model = "child-cheap".to_owned();
    let mut stream = service.stream(request).await.expect("starts");
    while stream.next_chunk().await.expect("chunks").is_some() {}

    let wire: serde_json::Value = serde_json::from_str(
        bodies
            .lock()
            .expect("bodies")
            .first()
            .map(String::as_str)
            .expect("the POST body was captured"),
    )
    .expect("the body is JSON");
    assert_eq!(
        wire["model"], "child-cheap",
        "the request's model_route.model reaches the wire, not the \
         route table's configured default: {wire}"
    );
}
