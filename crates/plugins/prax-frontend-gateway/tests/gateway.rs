//! Gateway behavior over real HTTP: admission idempotency, gap-free SSE,
//! the approval round-trip, auth.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::serve;
use futures_util::StreamExt;
use prax_agent_registry::registry::AgentRegistryService;
use prax_approval::approval::ApprovalService;
use prax_builtin_tools::{RewindTool, RunTool, WorkspaceRoot, WriteTool};
use prax_contract::llm::{ContentBlock, FinishReason, LlmFailure, LlmRequest, ModelRoute};
use prax_contract::prompt::SystemPrompt;
use prax_contract::session::SessionStore;
use prax_contract::tool::ToolImpl as _;
use prax_contract::tool::{ToolExecutor, ToolRegistry};
use prax_durable_react_agent_loop::driver::{BackoffPolicy, ModelClient, ReactDriver};
use prax_frontend_gateway::http::router;
use prax_frontend_gateway::state::{GatewayState, ModeSwitch};
use prax_llm_openai_provider::client::AssembledAttempt;
use prax_permission_policy::PermissionPolicyService;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_sessions::checkpoint::CheckpointPolicyService;
use prax_sessions::core::{InMemorySink, SessionCore};
use prax_shell::terminal::TerminalService;
use prax_shell::terminal_plugin::ConcreteTerminalExecutor;
use prax_system_prompt::prompt::SystemPromptService;
use prax_tools::executor::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyMode {
    AllowBash,
    AskBash,
}

/// Model that answers with one fixed text attempt.
struct EchoModel;

impl ModelClient for EchoModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "echo model says hi".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// Model that first calls bash (triggering an ASK approval), then stops.
/// Per-instance counter: parallel tests cannot steal each other's steps
/// (the old static counter made the approval test flake).
struct AskBashModel {
    calls: std::sync::atomic::AtomicUsize,
}

impl AskBashModel {
    fn new() -> Self {
        Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl ModelClient for AskBashModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::ToolCall {
                        id: prax_contract::tool::ToolCallId("call-1".to_owned()),
                        name: "builtin/run".to_owned(),
                        arguments: serde_json::json!({ "command": "echo approved-flow" })
                            .to_string(),
                    }],
                    finish: FinishReason::ToolCalls,
                    usage: None,
                    chunks: Vec::new(),
                })
            } else {
                Ok(AssembledAttempt {
                    content: vec![ContentBlock::Text {
                        text: "bash done".to_owned(),
                    }],
                    finish: FinishReason::Stop,
                    usage: None,
                    chunks: Vec::new(),
                })
            }
        })
    }
}

async fn spawn_gateway(
    model: Arc<dyn ModelClient>,
    policy_mode: PolicyMode,
) -> (String, Arc<GatewayState>) {
    spawn_gateway_with_token(model, policy_mode, None, None).await
}

/// [`spawn_gateway`] behind a static bearer token (`None` = auth off)
/// and with an optional runtime mode switch (`None` = the mode route
/// refuses).
async fn spawn_gateway_with_token(
    model: Arc<dyn ModelClient>,
    policy_mode: PolicyMode,
    token: Option<String>,
    mode_switch: Option<Arc<ModeSwitch>>,
) -> (String, Arc<GatewayState>) {
    spawn_gateway_with(
        model,
        policy_mode,
        GatewayFixtures {
            token,
            mode_switch,
            ..GatewayFixtures::default()
        },
    )
    .await
}

/// Optional seams for [`spawn_gateway_with`]: everything a route rig
/// attaches beyond the base harness. The default is the plain rig —
/// in-memory store, no optional seam, so every live-operation route
/// refuses honestly.
#[derive(Default)]
struct GatewayFixtures {
    /// The session store under everything (default: in-memory).
    store: Option<Arc<dyn SessionStore>>,
    /// Static bearer token (`None` = auth off).
    token: Option<String>,
    /// The runtime mode switch (`None` = the mode route refuses).
    mode_switch: Option<Arc<ModeSwitch>>,
    /// The workspace-trust lift (`None` = the trust route refuses).
    trust_switch: Option<Arc<prax_frontend_gateway::state::TrustSwitch>>,
    /// The live-posture read (`None` = the mode status route refuses).
    mode_status: Option<Arc<prax_frontend_gateway::state::ModeStatusRead>>,
    /// The compactor (`None` = the compact route refuses).
    compactor: Option<Arc<dyn prax_contract::session::Compactor>>,
    /// The gateway-side tool executor + registry (`None` = the rewind
    /// route refuses). The driver keeps its own registry either way.
    tools: Option<(Arc<dyn ToolExecutor>, Arc<dyn ToolRegistry>)>,
}

/// The full harness: the base assembly with `fixtures` attached. The
/// driver's tool registry stays the harness's own (bash only) — the
/// fixtures' executor/registry are the GATEWAY's tool seam, for routes
/// that run tools on the operator's behalf.
async fn spawn_gateway_with(
    model: Arc<dyn ModelClient>,
    policy_mode: PolicyMode,
    fixtures: GatewayFixtures,
) -> (String, Arc<GatewayState>) {
    let sessions: Arc<dyn SessionStore> = fixtures
        .store
        .unwrap_or_else(|| Arc::new(SessionCore::new(Arc::new(InMemorySink::new()))));
    let agents = Arc::new(AgentRegistryService::new(Arc::clone(&sessions)));
    let approvals = Arc::new(ApprovalService::new(Arc::clone(&sessions)));

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&sessions)));
    let policy = match policy_mode {
        PolicyMode::AskBash => {
            Policy::from_rules(vec![Rule::exact("builtin/run", Effect::Ask)], Effect::Deny)
        }
        PolicyMode::AllowBash => Policy::from_rules(
            vec![Rule::exact("builtin/run", Effect::Allow)],
            Effect::Deny,
        ),
    };
    let bash = Arc::new(RunTool::new(
        Arc::new(ConcreteTerminalExecutor {
            engine: Arc::new(TerminalService::default()),
        }),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(policy),
        }),
        Arc::clone(&approvals),
        Arc::clone(&checkpoint),
    ));

    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = Arc::new(ReactDriver::new(
        Arc::clone(&sessions),
        Arc::clone(&registry),
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "test".to_owned(),
            model: "test".to_owned(),
        },
        BackoffPolicy::default(),
    ));

    let state = GatewayState::new(sessions, agents, driver, fixtures.token);
    let state = match fixtures.mode_switch {
        Some(switch) => state.with_mode_switch(switch),
        None => state,
    };
    let state = match fixtures.trust_switch {
        Some(switch) => state.with_trust_switch(switch),
        None => state,
    };
    let state = match fixtures.mode_status {
        Some(read) => state.with_mode_status(read),
        None => state,
    };
    let state = match fixtures.compactor {
        Some(compactor) => state.with_compactor(compactor),
        None => state,
    };
    let state = match fixtures.tools {
        Some((executor, registry)) => state.with_tools(executor, registry),
        None => state,
    };
    let state = Arc::new(state);
    // The bridge attaches to THIS bash instance — parallel tests each
    // get their own decider (the process-global would be overwritten by
    // the next test's spawn).
    bash.attach_decider(state.decider_bridge());
    let bash_impl: Arc<dyn prax_tools::registry::ToolImpl> = bash;
    registry.register(bash_impl).expect("bash registers");

    let app = router(Arc::clone(&state)).inner;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let response = client.post(url).json(&body).send().await.expect("posts");
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, json)
}

#[tokio::test]
async fn agent_status_exposes_its_session_id() {
    let (base, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();
    let status = client
        .get(format!("{base}/v1/agents/{agent_id}/status"))
        .send()
        .await
        .expect("gets")
        .json::<serde_json::Value>()
        .await
        .expect("json");
    assert!(
        status["session_id"]
            .as_str()
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
        "frontends need the agent's session to follow events: {status}"
    );
}

#[tokio::test]
async fn sessions_and_agents_create_over_http() {
    let (base, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.get("session_id").is_some());

    let (status, body) =
        post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    assert_eq!(status, 200);
    assert!(body.get("agent_id").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn message_admission_is_idempotent() {
    let (base, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();

    let body = serde_json::json!({ "command_id": "cmd-1", "text": "hello" });
    let (first_status, first) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body.clone(),
    )
    .await;
    assert_eq!(first_status, 200);
    assert_eq!(first["admitted"], serde_json::json!(true));

    let (_, second) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body,
    )
    .await;
    assert_eq!(
        second["duplicate"],
        serde_json::json!(true),
        "replay admits nothing"
    );

    // One turn only: busy goes true then false.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status = client
        .get(format!("{base}/v1/agents/{agent_id}/status"))
        .send()
        .await
        .expect("gets")
        .json::<serde_json::Value>()
        .await
        .expect("json");
    assert_eq!(status["busy"], serde_json::json!(false), "turn finished");
}

#[tokio::test]
async fn sse_replays_history_from_cursor() {
    let (base, state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let session = state.create_session().expect("session");
    let handle = state.sessions.open(&session).expect("opens");
    handle
        .append(
            vec![prax_contract::session::SessionEventData::TurnStart {
                turn: prax_contract::session::TurnId(1),
            }],
            prax_sessions::core::now_millis(),
        )
        .expect("appends");

    let mut stream = client
        .get(format!("{base}/v1/sessions/{}/events", session.0))
        .send()
        .await
        .expect("opens SSE")
        .bytes_stream();
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
            Ok(Some(chunk)) => {
                seen.push_str(&String::from_utf8_lossy(&chunk.expect("chunk")));
                if seen.contains("turn/start") && seen.contains("user/message").not_yet() {
                    // first event is enough for catch-up proof here
                    break;
                }
                if seen.contains("turn/start") {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(
        seen.contains("turn/start"),
        "committed history replays over SSE: {seen}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_round_trip_over_http() {
    let (base, state) = spawn_gateway(Arc::new(AskBashModel::new()), PolicyMode::AskBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();

    // Subscribe BEFORE the message: broadcast does not replay, and the
    // ask fires within microseconds of admission.
    let mut feed = state.approval_feed();
    let body = serde_json::json!({ "command_id": "cmd-ask", "text": "run echo" });
    let (status, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    let notice = tokio::time::timeout(Duration::from_secs(5), feed.recv())
        .await
        .expect("an ask surfaces as a notice")
        .expect("notice arrives");
    assert!(notice.summary.contains("echo approved-flow"));

    let (status, delivered) = post_json(
        &client,
        &format!("{base}/v1/approvals/{}/respond", notice.approval),
        serde_json::json!({ "decision": "allow" }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(delivered["delivered"], serde_json::json!(true));

    // Double-respond is an idempotent no-op.
    let (_, again) = post_json(
        &client,
        &format!("{base}/v1/approvals/{}/respond", notice.approval),
        serde_json::json!({ "decision": "reject" }),
    )
    .await;
    assert_eq!(again["delivered"], serde_json::json!(false));

    // The turn finishes (bash ran through the human-approved ask).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let status = client
            .get(format!("{base}/v1/agents/{agent_id}/status"))
            .send()
            .await
            .expect("gets")
            .json::<serde_json::Value>()
            .await
            .expect("json");
        if status["busy"] == serde_json::json!(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Tiny helper trait so the SSE test can express "not yet".
trait NotYet {
    fn not_yet(&self) -> bool;
}
impl NotYet for bool {
    fn not_yet(&self) -> bool {
        !*self
    }
}

/// The pending-approvals snapshot is the reliable contract: an ask
/// appears in the list while the turn waits, and answering it over HTTP
/// unblocks the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_pending_list_round_trip() {
    let (base, _state) = spawn_gateway(Arc::new(AskBashModel::new()), PolicyMode::AskBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();

    let body = serde_json::json!({ "command_id": "cmd-pending-list", "text": "run echo" });
    let (status, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    // Poll the snapshot until the ask surfaces.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut notice = serde_json::Value::Null;
    while notice.is_null() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ask never appeared in the pending list"
        );
        let response = client
            .get(format!("{base}/v1/approvals/pending"))
            .send()
            .await
            .expect("gets");
        assert_eq!(response.status().as_u16(), 200);
        let value: serde_json::Value = response.json().await.expect("json");
        if let Some(found) = value["pending"].as_array().and_then(|list| list.first()) {
            notice = found.clone();
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let approval = notice["approval"].as_str().expect("bridge id").to_owned();
    assert!(
        notice["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("echo"),
        "notice carries the command: {notice}"
    );

    let (status, delivered) = post_json(
        &client,
        &format!("{base}/v1/approvals/{approval}/respond"),
        serde_json::json!({ "decision": "allow" }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(delivered["delivered"], serde_json::json!(true));

    // The turn settles once answered.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let status = client
            .get(format!("{base}/v1/agents/{agent_id}/status"))
            .send()
            .await
            .expect("gets")
            .json::<serde_json::Value>()
            .await
            .expect("json");
        if status["busy"] == serde_json::json!(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Sanity: the tokio-stream [`BroadcastStream`] wrapper itself must deliver
/// an item sent right after subscription (isolates wrapper vs handler).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_stream_wrapper_delivers() {
    let (tx, rx) = tokio::sync::broadcast::channel::<usize>(64);
    let mut stream = tokio_stream::wrappers::BroadcastStream::new(rx);
    let sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tx.send(42);
    });
    let item = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert!(item.is_ok(), "wrapper delivers: {item:?}");
    assert_eq!(item.expect("timed out").expect("open").expect("ok"), 42);
    let _ = sender.await;
}

/// Same wrapper test, but the send happens on a plain std thread — the
/// exact context the tool executor's `decide()` runs in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broadcast_stream_wrapper_delivers_from_std_thread() {
    let (tx, rx) = tokio::sync::broadcast::channel::<usize>(64);
    let mut stream = tokio_stream::wrappers::BroadcastStream::new(rx);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let sent = tx.send(42);
        eprintln!("[dbg] std-thread send result: {sent:?}");
    });
    let item = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert!(item.is_ok(), "wrapper delivers from std thread: {item:?}");
    let _ = handle.join();
}

/// A model whose live stream forwards text fragments through the
/// `complete_with` observer (the delta path a real provider takes).
struct DeltaModel;

impl ModelClient for DeltaModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        unreachable!("complete_with is the path under test")
    }

    fn complete_with<'a>(
        &'a self,
        _request: &'a LlmRequest,
        on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            on_chunk(&prax_contract::llm::LlmChunk::TextDelta {
                index: 0,
                fragment: "Hel".to_owned(),
            });
            on_chunk(&prax_contract::llm::LlmChunk::TextDelta {
                index: 0,
                fragment: "lo".to_owned(),
            });
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: "Hello".to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assistant_deltas_stream_but_never_ledger() {
    let (base, state) = spawn_gateway(Arc::new(DeltaModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();
    let status = client
        .get(format!("{base}/v1/agents/{agent_id}/status"))
        .send()
        .await
        .expect("status");
    let session_id = status.json::<serde_json::Value>().await.expect("json")["session_id"]
        .as_str()
        .expect("session")
        .to_owned();

    // Subscribe BEFORE the turn: transient deltas have no replay.
    let mut stream = client
        .get(format!("{base}/v1/sessions/{session_id}/events"))
        .send()
        .await
        .expect("sse")
        .bytes_stream();
    let body = serde_json::json!({ "command_id": "cmd-delta", "text": "say hello" });
    let (_, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body,
    )
    .await;
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline
        && !(seen.contains("assistant/delta") && seen.contains("assistant/message"))
    {
        match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
            Ok(Some(chunk)) => seen.push_str(&String::from_utf8_lossy(&chunk.expect("chunk"))),
            _ => break,
        }
    }
    assert!(
        seen.contains("assistant/delta") && seen.contains("\"fragment\":\"Hel\""),
        "transient deltas rode the SSE stream: {seen}"
    );

    // The settle wins and the ledger NEVER contains the delta tag.
    let agent_uuid = uuid::Uuid::parse_str(&agent_id).expect("agent uuid");
    let session = state
        .agent_session(&prax_contract::session::AgentId(agent_uuid))
        .expect("agent session");
    let handle = state.sessions.open(&session).expect("opens");
    let ledger_text = format!("{:?}", handle.events(None));
    assert!(
        !ledger_text.contains("assistant/delta"),
        "the transient feed must never ledger"
    );
}

/// The committed-events JSON page (`fetchEventPage` seam): paging
/// `after=<last returned seq>` continues gap-free, and `has_more`
/// tells the truth on every page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_json_page_is_gap_free_with_honest_has_more() {
    let (base, state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, created) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let session_uuid = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let session = prax_contract::session::SessionId(
        uuid::Uuid::parse_str(&session_uuid).expect("session uuid"),
    );
    let handle = state.sessions.open(&session).expect("opens");
    for turn in 1_u64..=7 {
        handle
            .append(
                vec![prax_contract::session::SessionEventData::TurnStart {
                    turn: prax_contract::session::TurnId(turn),
                }],
                prax_sessions::core::now_millis(),
            )
            .expect("appends");
    }

    let page = |after: u64, limit: u32| {
        let client = &client;
        let base = &base;
        let session_uuid = &session_uuid;
        async move {
            client
                .get(format!("{base}/v1/sessions/{session_uuid}/events.json"))
                .query(&[("after", after.to_string()), ("limit", limit.to_string())])
                .send()
                .await
                .expect("gets")
                .json::<serde_json::Value>()
                .await
                .expect("json")
        }
    };

    let first = page(0, 3).await;
    let seqs_of = |body: &serde_json::Value| -> Vec<u64> {
        body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line.as_str().expect("wire line"))
                    .expect("line json")["seq"]
                    .as_u64()
                    .expect("seq")
            })
            .collect()
    };
    assert_eq!(seqs_of(&first), vec![0, 1, 2], "first page");
    assert_eq!(first["has_more"], serde_json::json!(true));

    let second = page(2, 3).await;
    assert_eq!(
        seqs_of(&second),
        vec![3, 4, 5],
        "second page continues, no gap, no overlap"
    );
    assert_eq!(second["has_more"], serde_json::json!(true));

    let third = page(5, 3).await;
    assert_eq!(seqs_of(&third), vec![6], "final page");
    assert_eq!(third["has_more"], serde_json::json!(false));
}

/// The SSE id is the resume cursor: a browser-native `EventSource`
/// reconnect carries its last seen seq as the `Last-Event-ID` header —
/// the route must resume strictly after it when no `after` param is
/// present, and an explicit `after` still wins over the header.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sse_resume_honors_last_event_id_and_after_wins() {
    let (base, state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, created) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let session_uuid = created["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let session = prax_contract::session::SessionId(
        uuid::Uuid::parse_str(&session_uuid).expect("session uuid"),
    );
    let handle = state.sessions.open(&session).expect("opens");
    for turn in 1_u64..=5 {
        handle
            .append(
                vec![prax_contract::session::SessionEventData::TurnStart {
                    turn: prax_contract::session::TurnId(turn),
                }],
                prax_sessions::core::now_millis(),
            )
            .expect("appends");
    } // committed seqs 0..=4

    assert_eq!(
        resume_seqs(&client, &base, &session_uuid, "", Some("2")).await,
        vec![3, 4],
        "Last-Event-ID resumes strictly after the last seen seq"
    );
    assert_eq!(
        resume_seqs(&client, &base, &session_uuid, "?after=1", Some("2")).await,
        vec![2, 3, 4],
        "an explicit `after` wins over the header"
    );
    assert_eq!(
        resume_seqs(&client, &base, &session_uuid, "", None).await,
        vec![0, 1, 2, 3, 4],
        "no cursor anywhere replays the whole log"
    );
}

/// The seqs one SSE catch-up delivers for the given query/header.
fn resume_seqs<'a>(
    client: &'a reqwest::Client,
    base: &'a str,
    session_uuid: &'a str,
    query: &str,
    last_event_id: Option<&'a str>,
) -> impl Future<Output = Vec<u64>> + Send + 'a {
    let url = format!("{base}/v1/sessions/{session_uuid}/events{query}");
    async move {
        let mut request = client.get(url);
        if let Some(id) = last_event_id {
            request = request.header("Last-Event-ID", id);
        }
        let mut stream = request.send().await.expect("sse").bytes_stream();
        let mut text = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
                Ok(Some(chunk)) => {
                    text.push_str(&String::from_utf8_lossy(&chunk.expect("chunk")));
                }
                _ => break,
            }
        }
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|line| line["seq"].as_u64())
            .collect::<Vec<u64>>()
    }
}

/// Poll the agent until its turn settles (busy=false), bounded — used
/// by both cancel round-trips.
async fn wait_until_idle(client: &reqwest::Client, base: &str, agent_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status = client
            .get(format!("{base}/v1/agents/{agent_id}/status"))
            .send()
            .await
            .expect("gets")
            .json::<serde_json::Value>()
            .await
            .expect("json");
        if status["busy"] == serde_json::json!(false) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cancelled turn never settled: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// CC-F-08 + CC-B-13 over HTTP: a turn blocked on a human approval is
/// cancelled — the ask is rejected through the approval service's deny
/// path, and the drive loop settles `turn/end{reason:interrupted}`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_rejects_pending_approval_and_settles_interrupted() {
    let (base, state) = spawn_gateway(Arc::new(AskBashModel::new()), PolicyMode::AskBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();

    let body = serde_json::json!({ "command_id": "cmd-cancel", "text": "run echo" });
    let (_, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        body,
    )
    .await;
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    // Wait for the ask; the notice now carries the operation digest.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut notice = serde_json::Value::Null;
    while notice.is_null() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ask never appeared in the pending list"
        );
        let value: serde_json::Value = client
            .get(format!("{base}/v1/approvals/pending"))
            .send()
            .await
            .expect("gets")
            .json()
            .await
            .expect("json");
        if let Some(found) = value["pending"].as_array().and_then(|list| list.first()) {
            notice = found.clone();
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let hash = notice["operation_hash"]
        .as_str()
        .expect("digest")
        .to_owned();
    assert_eq!(
        hash.len(),
        16,
        "the ask carries the operation digest: {notice}"
    );

    let (_, cancelled) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/cancel"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        cancelled["cancelled"],
        serde_json::json!(true),
        "an in-flight turn cancels: {cancelled}"
    );

    // The turn settles busy=false promptly (the bridge was unblocked,
    // never left to time out).
    wait_until_idle(&client, &base, &agent_id).await;

    // The log: the pending ask was decided (rejected) and the turn ends
    // with the explicit interrupted reason.
    let agent_uuid = uuid::Uuid::parse_str(&agent_id).expect("agent uuid");
    let session = state
        .agent_session(&prax_contract::session::AgentId(agent_uuid))
        .expect("agent session");
    let events = state.sessions.open(&session).expect("opens").events(None);
    assert_eq!(
        events.last().map(|event| &event.data),
        Some(&prax_contract::session::SessionEventData::TurnEnd {
            turn: prax_contract::session::TurnId(1),
            reason: prax_contract::session::TurnEndReason::Interrupted,
        }),
        "interrupted settles last"
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            prax_contract::session::SessionEventData::Approval(
                prax_contract::session::ApprovalEvent::Decided { outcome, .. }
            ) if *outcome == prax_contract::session::ApprovalOutcome::Rejected
        )),
        "the pending ask was decided rejected, not left hanging"
    );
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            prax_contract::session::SessionEventData::ToolResult { outcome, .. }
            if matches!(outcome, prax_contract::tool::ToolOutcome::Failed { .. })
        )),
        "the tool settled denied"
    );
}

/// A model that streams one fragment, then stalls forever — the HTTP
/// cancel must cut the stream and settle the turn.
struct StalledStreamModel {
    streamed: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl std::fmt::Debug for StalledStreamModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StalledStreamModel").finish_non_exhaustive()
    }
}

impl ModelClient for StalledStreamModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        unreachable!("complete_with is the path under test")
    }

    fn complete_with<'a>(
        &'a self,
        _request: &'a LlmRequest,
        on_chunk: &'a (dyn Fn(&prax_contract::llm::LlmChunk) + Send + Sync),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            on_chunk(&prax_contract::llm::LlmChunk::TextDelta {
                index: 0,
                fragment: "half a".to_owned(),
            });
            if let Some(signal) = self
                .streamed
                .lock()
                .expect("stream signal lock poisoned")
                .take()
            {
                let _ = signal.send(());
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("the stall is dropped before completing")
        })
    }
}

/// Cancelling a mid-stream turn over HTTP settles it interrupted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_mid_stream_over_http_settles_interrupted() {
    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
    let model = Arc::new(StalledStreamModel {
        streamed: Mutex::new(Some(signal_tx)),
    });
    let (base, state) = spawn_gateway(model, PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();

    let (_, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        serde_json::json!({ "command_id": "cmd-stall", "text": "talk slowly" }),
    )
    .await;
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    // The fragment is out — the stream is stalled.
    tokio::time::timeout(Duration::from_secs(5), signal_rx)
        .await
        .expect("the model streamed")
        .expect("signal");

    let (_, cancelled) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/cancel"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(cancelled["cancelled"], serde_json::json!(true));

    wait_until_idle(&client, &base, &agent_id).await;

    let agent_uuid = uuid::Uuid::parse_str(&agent_id).expect("agent uuid");
    let session = state
        .agent_session(&prax_contract::session::AgentId(agent_uuid))
        .expect("agent session");
    let events = state.sessions.open(&session).expect("opens").events(None);
    assert_eq!(
        events.last().map(|event| &event.data),
        Some(&prax_contract::session::SessionEventData::TurnEnd {
            turn: prax_contract::session::TurnId(1),
            reason: prax_contract::session::TurnEndReason::Interrupted,
        }),
        "interrupted settles last"
    );
}

/// Committed SSE frames carry `id: <seq>` (Last-Event-ID fuel);
/// transient delta frames stay id-less — they must never anchor a
/// cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_frames_carry_sse_ids_deltas_do_not() {
    let (base, _state) = spawn_gateway(Arc::new(DeltaModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();
    let session_id = client
        .get(format!("{base}/v1/agents/{agent_id}/status"))
        .send()
        .await
        .expect("status")
        .json::<serde_json::Value>()
        .await
        .expect("json")["session_id"]
        .as_str()
        .expect("session")
        .to_owned();

    // Subscribe BEFORE the turn: an empty log means every frame arrives
    // live, with nothing in the catch-up prefix.
    let mut stream = client
        .get(format!("{base}/v1/sessions/{session_id}/events"))
        .send()
        .await
        .expect("sse")
        .bytes_stream();
    let (_, admitted) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        serde_json::json!({ "command_id": "cmd-ids", "text": "say hello" }),
    )
    .await;
    assert_eq!(admitted["admitted"], serde_json::json!(true));

    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !seen.contains("turn/start") {
        match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
            Ok(Some(chunk)) => seen.push_str(&String::from_utf8_lossy(&chunk.expect("chunk"))),
            _ => break,
        }
    }
    assert!(seen.contains("assistant/delta"), "deltas arrived: {seen}");
    for frame in seen.split("\n\n") {
        let is_delta = frame.contains("assistant/delta");
        let is_committed = frame.contains("turn/start") || frame.contains("user/message");
        if is_delta {
            assert!(
                !frame.contains("id:"),
                "a transient delta frame must be id-less: {frame:?}"
            );
        }
        if is_committed {
            assert!(
                frame.contains("id:"),
                "a committed frame must carry its seq as the SSE id: {frame:?}"
            );
        }
    }
}

/// The dev-loopback CORS posture: loopback origins preflight clean with
/// auth+content-type allowed; a non-loopback origin gets no allow
/// headers at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cors_allows_loopback_origins_only() {
    let (base, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();

    let preflight = |origin: &str| {
        let client = &client;
        let base = base.clone();
        let origin = origin.to_owned();
        async move {
            client
                .request(reqwest::Method::OPTIONS, format!("{base}/v1/agents"))
                .header("Origin", &origin)
                .header("Access-Control-Request-Method", "POST")
                .header(
                    "Access-Control-Request-Headers",
                    "authorization, content-type",
                )
                .send()
                .await
                .expect("preflights")
        }
    };

    for origin in ["http://localhost:5173", "http://127.0.0.1:4173"] {
        let response = preflight(origin).await;
        let allow = response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        assert_eq!(
            allow.as_deref(),
            Some(origin),
            "loopback origin {origin} is allowed"
        );
    }
    for origin in [
        "http://localhost.evil.com:5173",
        "http://127.0.0.10:8",
        "https://example.com",
    ] {
        let response = preflight(origin).await;
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none(),
            "non-loopback origin {origin} must get no allow headers"
        );
    }

    // A real (simple) GET with a loopback Origin is answered with CORS
    // headers, so the browser hands the response to the SPA.
    let response = client
        .get(format!("{base}/v1/approvals/pending"))
        .header("Origin", "http://localhost:5173")
        .send()
        .await
        .expect("gets");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:5173"),
        "simple GET carries the loopback allow"
    );
}

/// A model whose step fails fatally — the turn dies with nowhere to go.
struct FatalModel;

impl ModelClient for FatalModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            Err(LlmFailure {
                message: prax_contract::error::SafeString("mock provider down".to_owned()),
                code: prax_contract::error::ProviderFailureCode("mock_fatal".to_owned()),
                kind: prax_contract::llm::FailureKind::Unauthorized,
                status: Some(401),
                provider_request_id: None,
                retry_after: None,
            })
        })
    }
}

/// A turn whose driver fails is never silent: the spawned task logs the
/// error AND surfaces a durable system note on the agent's session, so
/// a frontend polling events sees why the turn died.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_turn_leaves_a_durable_note() {
    let (base, state) = spawn_gateway(Arc::new(FatalModel), PolicyMode::AllowBash).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_id = agent["agent_id"].as_str().expect("id").to_owned();
    let agent_uuid = uuid::Uuid::parse_str(&agent_id).expect("agent uuid");
    let agent = prax_contract::session::AgentId(agent_uuid);
    let session = state.agent_session(&agent).expect("agent session");

    // Submit directly through the state seam: the HTTP round-trip is
    // covered elsewhere; what matters here is the spawned task's error
    // path.
    let command = prax_contract::auth::CommandId(uuid::Uuid::new_v4().to_string());
    let admitted = state
        .submit_message(&agent, command, "trigger a failure".to_owned())
        .expect("admits");
    assert!(admitted, "first admission spawns the turn");

    // The note is written by the spawned task AFTER the turn dies; poll
    // the ledger (busy can flip false a moment before the note commits).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut note_seen = None;
    while tokio::time::Instant::now() < deadline {
        let events = state.sessions.open(&session).expect("opens").events(None);
        note_seen = events.iter().find_map(|event| match &event.data {
            prax_contract::session::SessionEventData::SystemMessage { message, .. } => {
                Some(message.clone())
            }
            _ => None,
        });
        if note_seen.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let note = note_seen.expect("the failed turn must surface a durable system note");
    assert!(
        note.contains("mock provider down"),
        "the note carries the failure: {note}"
    );

    // The turn itself settled honestly before the note.
    let events = state.sessions.open(&session).expect("opens").events(None);
    assert!(
        events.iter().any(|event| matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd { .. }
        )),
        "the failed turn still closed its bracket"
    );
}

// ---------- crash self-heal + compaction honesty (state level) ----------

/// A scripted model: pops one text answer per call, "done" when the
/// script runs dry.
struct ScriptedTextModel {
    responses: Mutex<Vec<&'static str>>,
}

impl ModelClient for ScriptedTextModel {
    fn complete<'a>(
        &'a self,
        _request: &'a LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AssembledAttempt, LlmFailure>> + Send + 'a>,
    > {
        Box::pin(async move {
            let next = self.responses.lock().expect("script lock poisoned").pop();
            Ok(AssembledAttempt {
                content: vec![ContentBlock::Text {
                    text: next.unwrap_or("done").to_owned(),
                }],
                finish: FinishReason::Stop,
                usage: None,
                chunks: Vec::new(),
            })
        })
    }
}

/// A state-level rig without HTTP: enough wiring to drive
/// `submit_message`'s spawned turn task — the crash self-heal and
/// post-turn compaction paths — with an optional compaction service.
/// The compactor, when given, is mounted under the CONTRACT slot in
/// the DRIVER's context: the trigger lives in the loop's turn
/// boundary now, exactly as the boot's compaction plugin publishes
/// it. Returns the state, one admitted agent, and that agent's
/// session.
fn state_rig(
    model: Arc<dyn ModelClient>,
    compaction: Option<Arc<dyn prax_contract::session::Compactor>>,
) -> (
    Arc<GatewayState>,
    prax_contract::session::AgentId,
    prax_contract::session::SessionId,
) {
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let agents = Arc::new(AgentRegistryService::new(Arc::clone(&sessions)));

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let mut driver = ReactDriver::new(
        Arc::clone(&sessions),
        Arc::clone(&registry),
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "test".to_owned(),
            model: "test".to_owned(),
        },
        BackoffPolicy::default(),
    );
    if let Some(compactor) = compaction {
        // Publication is generation-owned: it persists with the root
        // fiber, so the guard need not outlive the spawned turn.
        let context = cordis_core::Context::new();
        let _seat = context
            .provide(Arc::new(prax_contract::session::CompactorSlot {
                compactor,
            }))
            .expect("the compactor seats under the slot");
        driver = driver.with_context(context);
    }
    let driver = Arc::new(driver);

    let state = Arc::new(GatewayState::new(sessions, agents, driver, None));
    let agent = state.create_agent().expect("agent");
    let session = state.agent_session(&agent).expect("agent session");
    (state, agent, session)
}

/// Poll the ledger until `expected` turn/end events have committed —
/// the spawned turn task settles asynchronously (busy can flip early).
async fn wait_for_turn_ends(
    state: &GatewayState,
    session: &prax_contract::session::SessionId,
    expected: usize,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let events = state.sessions.open(session).expect("opens").events(None);
        let ends = count_turn_brackets(&events).1;
        if ends >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "turns never settled: {ends} turn/ends, wanted {expected}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The ledger's turn bracket counts: (starts, ends).
fn count_turn_brackets(events: &[prax_contract::session::SessionEvent]) -> (usize, usize) {
    let mut starts = 0;
    let mut ends = 0;
    for event in events {
        match &event.data {
            prax_contract::session::SessionEventData::TurnStart { .. } => starts += 1,
            prax_contract::session::SessionEventData::TurnEnd { .. } => ends += 1,
            _ => {}
        }
    }
    (starts, ends)
}

/// Whether `turn` ended with the `Completed` reason.
fn turn_completed(events: &[prax_contract::session::SessionEvent], turn: u64) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd {
                turn: prax_contract::session::TurnId(at),
                reason: prax_contract::session::TurnEndReason::Completed,
            } if *at == turn
        )
    })
}

/// The event position where `turn` ended.
fn position_of_turn_end(
    events: &[prax_contract::session::SessionEvent],
    turn: u64,
) -> Option<usize> {
    events.iter().position(|event| {
        matches!(
            &event.data,
            prax_contract::session::SessionEventData::TurnEnd {
                turn: prax_contract::session::TurnId(at),
                ..
            } if *at == turn
        )
    })
}

/// MED (round-1): after a crash, the shipped gateway started turn N+1
/// while turn N was still open (nested open brackets) — both resume
/// mechanisms were unreachable in shipped boots. The next message must
/// resume the stranded turn first (the driver now refuses to nest),
/// then run the new ask as its own turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn next_message_after_crash_resumes_the_open_turn_instead_of_nesting() {
    let model = Arc::new(ScriptedTextModel {
        responses: Mutex::new(vec!["fresh answer", "resumed!"]),
    });
    let (state, agent, session) = state_rig(model, None);
    let handle = state.sessions.open(&session).expect("opens");
    handle
        .append(
            vec![
                prax_contract::session::SessionEventData::TurnStart {
                    turn: prax_contract::session::TurnId(1),
                },
                prax_contract::session::SessionEventData::StepStart {
                    turn: prax_contract::session::TurnId(1),
                    step: prax_contract::session::StepId(1),
                },
            ],
            prax_sessions::core::now_millis(),
        )
        .expect("crash-shaped log");

    let command = prax_contract::auth::CommandId(uuid::Uuid::new_v4().to_string());
    let admitted = state
        .submit_message(&agent, command, "the next ask".to_owned())
        .expect("admits");
    assert!(admitted, "first admission spawns the self-healing turn");

    // The spawned task resumes turn 1, then runs the message as turn 2.
    wait_for_turn_ends(&state, &session, 2).await;

    let events = state.sessions.open(&session).expect("opens").events(None);
    let (starts, ends) = count_turn_brackets(&events);
    assert_eq!(
        starts, ends,
        "no nested open brackets — every turn/start closed: {starts} starts vs {ends} ends"
    );
    assert!(
        turn_completed(&events, 1),
        "the crashed turn was resumed to completion, not abandoned"
    );

    // The stranded turn closed BEFORE the new ask was admitted — the
    // user's message then ran as its own turn, never silently dropped.
    let turn1_end = position_of_turn_end(&events, 1).expect("turn 1 ended");
    let next_ask = events
        .iter()
        .position(|event| {
            matches!(
                &event.data,
                prax_contract::session::SessionEventData::UserMessage {
                    message: prax_contract::llm::RequestMessage::User { content },
                    ..
                } if content.iter().any(|block| matches!(
                    block,
                    prax_contract::llm::ContentBlock::Text { text } if text == "the next ask"
                ))
            )
        })
        .expect("the new ask was admitted as a user message");
    assert!(
        turn1_end < next_ask,
        "the stranded turn settled before the new message entered: {turn1_end} vs {next_ask}"
    );
    assert!(
        turn_completed(&events, 2),
        "the new ask ran as its own turn and completed"
    );
}

/// LOW (round-1): the gateway dropped compaction errors completely —
/// a persistently failing compaction would drive the session into
/// context-length failures invisibly. The failure must land as the same
/// durable `SystemMessage` note pattern the turn-failure handler uses.
///
/// The failure is injected through the CONTRACT seam (a compactor that
/// always refuses), not through the real engine's boundary rule: since
/// the round-3 orphan repair, the driver settles an abandoned tool call
/// before the next message, so the real engine would now SUCCEED on this
/// history — and the note path is exactly what this test exists to pin.
/// A `NoSummarizer` here used to be the trigger; it no longer is.
struct AlwaysFailingCompactor;

impl prax_contract::session::Compactor for AlwaysFailingCompactor {
    fn should_compact(&self, _session: &prax_contract::session::SessionHandle) -> bool {
        true
    }
    fn compact<'a>(
        &'a self,
        _session: &'a prax_contract::session::SessionHandle,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::session::CompactionId,
                        prax_compaction::compact::CompactionError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Err(prax_compaction::compact::CompactionError::UnsafeBoundary) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compaction_failure_is_named_in_the_session() {
    let compaction: Arc<dyn prax_contract::session::Compactor> = Arc::new(AlwaysFailingCompactor);
    let model = Arc::new(ScriptedTextModel {
        responses: Mutex::new(vec!["fine"]),
    });
    let (state, agent, session) = state_rig(model, Some(compaction));

    let command = prax_contract::auth::CommandId(uuid::Uuid::new_v4().to_string());
    let admitted = state
        .submit_message(&agent, command, "compact-killer".to_owned())
        .expect("admits");
    assert!(admitted, "the message admits and spawns the turn");

    // The turn completes, the post-turn compaction refuses, and the
    // refusal must be named durably — poll the ledger for the note.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut note_seen = None;
    while tokio::time::Instant::now() < deadline {
        let events = state.sessions.open(&session).expect("opens").events(None);
        note_seen = events.iter().find_map(|event| match &event.data {
            prax_contract::session::SessionEventData::SystemMessage { message, .. }
                if message.contains("compaction failed") =>
            {
                Some(message.clone())
            }
            _ => None,
        });
        if note_seen.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let note = note_seen.expect("the failed compaction must be named in the session");
    assert!(
        !note.is_empty(),
        "the note carries the actual compaction failure: {note}"
    );
}

/// The bearer gate through the public surface (`GatewayState::new` +
/// `router` over real HTTP). The token is DATA handed in at
/// construction — never an environment read — and the gate had no test
/// on it: with no token configured every route is open, as before;
/// with one configured, a request without the header or with a wrong
/// bearer is 401 and the right bearer passes.
#[tokio::test]
async fn bearer_token_gates_every_route() {
    let client = reqwest::Client::new();
    let route = "/v1/approvals/pending";

    let (open, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let status = client
        .get(format!("{open}{route}"))
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    assert_eq!(status, 200, "no token configured: the route is open");

    let (gated, _state) = spawn_gateway_with_token(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        Some("s3cret".to_owned()),
        None,
    )
    .await;
    let url = format!("{gated}{route}");
    let missing = client
        .get(&url)
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    let wrong = client
        .get(&url)
        .bearer_auth("wrong")
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    let right = client
        .get(&url)
        .bearer_auth("s3cret")
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    assert_eq!(missing, 401, "a request without a bearer is refused");
    assert_eq!(wrong, 401, "a wrong bearer is refused");
    assert_eq!(right, 200, "the right bearer passes");
}

/// Round 3 (RFC 9110 11.2): the auth-scheme is case-insensitive — a
/// lowercase `bearer` used to bounce with 401 because the header was
/// matched against the literal `Bearer ` prefix. Any case spelling
/// must authenticate, while the TOKEN itself stays case-sensitive.
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let client = reqwest::Client::new();
    let route = "/v1/approvals/pending";
    let (gated, _state) = spawn_gateway_with_token(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        Some("s3cret".to_owned()),
        None,
    )
    .await;
    let url = format!("{gated}{route}");
    for scheme in ["bearer", "BEARER", "BeArEr"] {
        let status = client
            .get(&url)
            .header("Authorization", format!("{scheme} s3cret"))
            .send()
            .await
            .expect("gets")
            .status()
            .as_u16();
        assert_eq!(
            status, 200,
            "scheme `{scheme}` must match case-insensitively (RFC 9110)"
        );
    }
    let status = client
        .get(&url)
        .header("Authorization", "bearer S3CRET")
        .send()
        .await
        .expect("gets")
        .status()
        .as_u16();
    assert_eq!(
        status, 401,
        "case-insensitivity covers the scheme, not the token"
    );
}

/// RED (p0a): the runtime mode switch. `POST /v1/mode` acknowledges a
/// known mode with 200, refuses an unknown name with 400 carrying the
/// honest reason, and a gateway with NO switch wired refuses honestly
/// rather than pretending the mode changed.
#[tokio::test]
async fn the_mode_route_switches_known_modes_and_refuses_the_rest() {
    let switch_calls = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::clone(&switch_calls);
    let switch: Arc<ModeSwitch> = Arc::new(move |mode: &str| {
        // The composition-root stand-in: only the four known names pass.
        match mode {
            "default" | "permissive" | "plan" | "accept-edits" => {
                calls
                    .lock()
                    .expect("switch-calls lock poisoned")
                    .push(mode.to_owned());
                Ok(())
            }
            other => Err(format!("unknown mode \"{other}\"")),
        }
    });
    let (base, _state) = spawn_gateway_with_token(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        None,
        Some(switch),
    )
    .await;
    let client = reqwest::Client::new();
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/mode"),
        serde_json::json!({ "mode": "plan" }),
    )
    .await;
    assert_eq!(status, 200, "a known mode is acknowledged: {body}");
    assert_eq!(body, serde_json::json!({ "mode": "plan" }));

    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/mode"),
        serde_json::json!({ "mode": "yolo" }),
    )
    .await;
    assert_eq!(status, 400, "an unknown mode is refused: {body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("yolo"),
        "the refusal names the bad mode: {body}"
    );
    assert_eq!(
        *switch_calls.lock().expect("switch-calls lock poisoned"),
        vec!["plan".to_owned()],
        "the switch saw exactly the accepted mode"
    );

    let (plain, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let (status, body) = post_json(
        &client,
        &format!("{plain}/v1/mode"),
        serde_json::json!({ "mode": "plan" }),
    )
    .await;
    assert_eq!(status, 400, "no switch wired: the route refuses: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no mode switch"),
        "the refusal says what is missing: {body}"
    );
}

// ---------- the TUI-over-gateway routes (gw part 1) ----------

/// The `(status, body)` of a GET whose answer must be JSON (an empty or
/// non-JSON body degrades to the text, like [`post_json`]).
async fn get_json(client: &reqwest::Client, url: &str) -> (u16, serde_json::Value) {
    let response = client.get(url).send().await.expect("gets");
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, json)
}

/// RED (gw part 1, sessions): the durable listing over HTTP — the fact
/// `--continue` needs (newest durable log first) without the frontend
/// ever touching the store's directory. Every entry carries the last
/// durable write.
#[tokio::test]
async fn sessions_list_orders_most_recent_first() {
    let dir = std::env::temp_dir().join(format!("prax-gw-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sink = prax_sessions::jsonl::JsonlSink::open(dir.join("sessions")).expect("sink opens");
    let store: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(sink)));
    let (base, state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            store: Some(store),
            ..GatewayFixtures::default()
        },
    )
    .await;
    let client = reqwest::Client::new();
    let (status, first) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 200);
    let first_id = first["session_id"].as_str().expect("id").to_owned();
    let (_, second) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let second_id = second["session_id"].as_str().expect("id").to_owned();

    // Write to the FIRST session again: its mtime becomes the newest —
    // exactly the ordering fact `--continue` consumes. The wait keeps
    // the two writes on different sides of the filesystem's timestamp
    // granularity (a tie would order by readdir chance).
    tokio::time::sleep(Duration::from_millis(20)).await;
    let first_uuid = uuid::Uuid::parse_str(&first_id).expect("uuid");
    state
        .sessions
        .open(&prax_contract::session::SessionId(first_uuid))
        .expect("opens")
        .append(
            vec![prax_contract::session::SessionEventData::TurnStart {
                turn: prax_contract::session::TurnId(1),
            }],
            prax_sessions::core::now_millis(),
        )
        .expect("appends");

    let (status, listed) = get_json(&client, &format!("{base}/v1/sessions")).await;
    assert_eq!(status, 200, "the listing answers: {listed}");
    let ids: Vec<&str> = listed["sessions"]
        .as_array()
        .expect("a sessions array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("an id"))
        .collect();
    assert_eq!(
        ids,
        vec![first_id.as_str(), second_id.as_str()],
        "the newest durable write lists first: {listed}"
    );
    assert!(
        listed["sessions"][0]["modified"].is_u64(),
        "each entry carries its last durable write: {listed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A compactor stub with a fixed outcome — the manual-compaction route
/// drives it through the CONTRACT seam, exactly as the loop does.
struct StubCompactor {
    outcome: Result<prax_contract::session::CompactionId, prax_contract::session::CompactionError>,
}

impl std::fmt::Debug for StubCompactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StubCompactor").finish_non_exhaustive()
    }
}

impl prax_contract::session::Compactor for StubCompactor {
    fn should_compact(&self, _session: &prax_contract::session::SessionHandle) -> bool {
        false
    }
    fn compact<'a>(
        &'a self,
        _session: &'a prax_contract::session::SessionHandle,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        prax_contract::session::CompactionId,
                        prax_contract::session::CompactionError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { self.outcome.clone() })
    }
}

/// RED (gw part 1, compact): `POST /v1/sessions/{id}/compact` compacts
/// through the wired compactor and returns the compaction id; a refused
/// compaction is 400 with the honest reason; an unknown session is 404;
/// a gateway with no compactor wired refuses instead of pretending.
#[tokio::test]
async fn compact_route_compacts_and_names_refusals() {
    let client = reqwest::Client::new();
    let marker = prax_contract::session::CompactionId(uuid::Uuid::new_v4());
    let compactor: Arc<dyn prax_contract::session::Compactor> = Arc::new(StubCompactor {
        outcome: Ok(marker.clone()),
    });
    let (base, _state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            compactor: Some(compactor),
            ..GatewayFixtures::default()
        },
    )
    .await;
    let (_, created) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let sid = created["session_id"].as_str().expect("id").to_owned();
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions/{sid}/compact"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 200, "the compaction is acknowledged: {body}");
    assert_eq!(
        body["compaction"].as_str(),
        Some(marker.0.to_string()).as_deref(),
        "the compaction id comes back: {body}"
    );

    // A refused compaction (the failing stub) is 400 with the reason.
    let failing: Arc<dyn prax_contract::session::Compactor> = Arc::new(AlwaysFailingCompactor);
    let (refusing, _state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            compactor: Some(failing),
            ..GatewayFixtures::default()
        },
    )
    .await;
    let (_, created) = post_json(
        &client,
        &format!("{refusing}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let sid = created["session_id"].as_str().expect("id").to_owned();
    let (status, body) = post_json(
        &client,
        &format!("{refusing}/v1/sessions/{sid}/compact"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        status, 400,
        "a refused compaction is the client's ask: {body}"
    );
    assert!(
        !body["error"].as_str().unwrap_or_default().is_empty(),
        "the refusal carries the compaction error: {body}"
    );

    // An unknown session is the client's missing resource: 404.
    let unknown = uuid::Uuid::new_v4();
    let (status, body) = post_json(
        &client,
        &format!("{refusing}/v1/sessions/{unknown}/compact"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 404, "an unknown session is not found: {body}");

    // No compactor wired: the honest refusal, never a pretend success.
    let (unwired, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let (status, body) = post_json(
        &client,
        &format!("{unwired}/v1/sessions/{unknown}/compact"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 400, "no compactor wired: the route refuses: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no compactor"),
        "the refusal says what is missing: {body}"
    );
}

/// The composition-root stand-ins for the trust + posture routes: a
/// shared trust cell — the lift flips it, the read reports it — so the
/// two seams cannot disagree, exactly the one-source-of-the-fact shape
/// the boot's composition keeps.
fn trust_standins() -> (
    Arc<prax_frontend_gateway::state::TrustSwitch>,
    Arc<prax_frontend_gateway::state::ModeStatusRead>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let trusted = Arc::new(AtomicBool::new(false));
    let lift_cell = Arc::clone(&trusted);
    let trust_switch: Arc<prax_frontend_gateway::state::TrustSwitch> = Arc::new(move || {
        lift_cell.store(true, Ordering::SeqCst);
        Ok("default".to_owned())
    });
    let read_cell = Arc::clone(&trusted);
    let mode_status: Arc<prax_frontend_gateway::state::ModeStatusRead> = Arc::new(move || {
        let trusted = read_cell.load(Ordering::SeqCst);
        prax_frontend_gateway::state::ModeStatus {
            mode: if trusted {
                "default".to_owned()
            } else {
                "restricted".to_owned()
            },
            trusted,
            model: "route-x".to_owned(),
        }
    });
    (trust_switch, mode_status)
}

/// RED (gw part 1, trust + mode status): `POST /v1/trust` lifts through
/// the wired composition seam (the fail-closed lift — a refused write
/// stays restricted) and `GET /v1/mode` reports the SAME cells the
/// switches mutate, untrusted posture included. Unwired seams refuse.
#[tokio::test]
async fn the_trust_route_lifts_and_the_mode_route_reports_the_live_posture() {
    let client = reqwest::Client::new();
    let (trust_switch, mode_status) = trust_standins();
    let (base, _state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            trust_switch: Some(trust_switch),
            mode_status: Some(mode_status),
            ..GatewayFixtures::default()
        },
    )
    .await;

    let (status, body) = get_json(&client, &format!("{base}/v1/mode")).await;
    assert_eq!(status, 200, "the posture reads: {body}");
    assert_eq!(
        body,
        serde_json::json!({ "mode": "restricted", "trusted": false, "model": "route-x" }),
        "the untrusted posture reads honestly: {body}"
    );

    let (status, body) =
        post_json(&client, &format!("{base}/v1/trust"), serde_json::json!({})).await;
    assert_eq!(status, 200, "the lift is acknowledged: {body}");
    assert_eq!(
        body,
        serde_json::json!({ "trusted": true, "posture": "default" }),
        "the answer carries the posture the policy now carries: {body}"
    );
    let (_, body) = get_json(&client, &format!("{base}/v1/mode")).await;
    assert_eq!(
        body["trusted"],
        serde_json::json!(true),
        "the read follows the lift: {body}"
    );
    assert_eq!(
        body["mode"],
        serde_json::json!("default"),
        "the mode line follows the lift: {body}"
    );

    // A refused lift (the trust-record write failed) is 400 with the
    // honest reason, and nothing lifted.
    let refusing: Arc<prax_frontend_gateway::state::TrustSwitch> =
        Arc::new(|| Err("could not write the trust record".to_owned()));
    let (broken, _state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            trust_switch: Some(refusing),
            ..GatewayFixtures::default()
        },
    )
    .await;
    let (status, body) = post_json(
        &client,
        &format!("{broken}/v1/trust"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 400, "a refused lift is the client's ask: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("could not write the trust record"),
        "the refusal carries the write failure: {body}"
    );

    // Unwired seams refuse honestly — never a pretend posture.
    let (unwired, _state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let (status, body) = post_json(
        &client,
        &format!("{unwired}/v1/trust"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        status, 400,
        "no trust switch wired: the route refuses: {body}"
    );
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no trust switch"),
        "the refusal says what is missing: {body}"
    );
    let (status, body) = get_json(&client, &format!("{unwired}/v1/mode")).await;
    assert_eq!(
        status, 400,
        "no posture read wired: the route refuses: {body}"
    );
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no mode status"),
        "the refusal says what is missing: {body}"
    );
}

/// The rewind rig: a real session store, checkpoint ledger, and a tool
/// registry carrying write + rewind (Allow policy on write), wired as
/// the gateway's tool seam. The write tool is held out for seeding
/// mutations through its own invoke path.
struct RewindRig {
    /// The fixtures for [`spawn_gateway_with`] (store + tools attached).
    fixtures: GatewayFixtures,
    /// The workspace root the tools are confined to.
    root: WorkspaceRoot,
    /// The write tool, for seeding a rewritable mutation.
    write: Arc<WriteTool>,
}

fn rewind_rig() -> RewindRig {
    let root_dir = std::env::temp_dir().join(format!("prax-gw-rewind-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root_dir);
    std::fs::create_dir_all(&root_dir).expect("workspace dir");
    let root = WorkspaceRoot::new(root_dir);
    let sink: Arc<dyn prax_sessions::core::EventSink> = Arc::new(InMemorySink::new());
    let store: Arc<dyn SessionStore> = Arc::new(SessionCore::new(sink));
    let checkpoint = Arc::new(CheckpointPolicyService::new(Arc::clone(&store)));
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let write = Arc::new(WriteTool::new(
        root.clone(),
        Arc::new(PermissionPolicyService {
            policy: Arc::new(Policy::from_rules(
                vec![Rule::exact("builtin/write", Effect::Allow)],
                Effect::Deny,
            )),
        }),
        Arc::new(ApprovalService::new(Arc::clone(&store))),
        Arc::clone(&checkpoint),
    ));
    let write_impl = Arc::<WriteTool>::clone(&write);
    registry
        .register(write_impl)
        .expect("the write tool registers");
    let ledger: Arc<dyn prax_contract::ledger::EffectLedger> = checkpoint;
    let rewind_tool = Arc::new(RewindTool::new(Arc::clone(&store), root.clone(), ledger));
    registry
        .register(rewind_tool)
        .expect("the rewind tool registers");
    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    RewindRig {
        fixtures: GatewayFixtures {
            store: Some(store),
            tools: Some((executor, registry)),
            ..GatewayFixtures::default()
        },
        root,
        write,
    }
}

/// RED (gw part 1, rewind): `POST /v1/sessions/{id}/rewind` runs the
/// `builtin/rewind` tool's exact invoke path — list, pick the latest,
/// restore — and returns its note. An empty session refuses; a restored
/// file holds its BEFORE bytes; the second rewind refuses (the first
/// already undid the only rewritable operation); an unwired gateway
/// refuses.
#[tokio::test]
async fn rewind_route_restores_the_latest_mutation_and_names_refusals() {
    let rig = rewind_rig();
    let root = rig.root.clone();
    let (base, state) =
        spawn_gateway_with(Arc::new(EchoModel), PolicyMode::AllowBash, rig.fixtures).await;
    let client = reqwest::Client::new();
    let (_, agent) = post_json(&client, &format!("{base}/v1/agents"), serde_json::json!({})).await;
    let agent_uuid = uuid::Uuid::parse_str(agent["agent_id"].as_str().expect("id")).expect("uuid");
    let agent = prax_contract::session::AgentId(agent_uuid);
    let session = state.agent_session(&agent).expect("agent session");

    // Nothing rewritable yet: the route refuses with the honest reason.
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions/{}/rewind", session.0),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 400, "an unmutated session refuses: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("nothing to rewind"),
        "the refusal says the session has nothing rewritable: {body}"
    );

    // Seed the session's latest file mutation through the write tool's
    // own invoke path (the same settle shape a model-driven write takes).
    std::fs::write(root.as_path().join("notes.txt"), "the original").expect("seed file");
    let ctx = prax_contract::tool::ToolContext {
        session: session.clone(),
        agent,
        cancellation: prax_contract::tool::CancellationToken::new(),
    };
    let outcome = rig
        .write
        .invoke_with_session(
            &ctx,
            &serde_json::json!({ "path": "notes.txt", "content": "overwritten" }),
        )
        .expect("the write settles session-aware");
    assert!(
        matches!(outcome, prax_contract::tool::ToolOutcome::Succeeded { .. }),
        "the write landed: {outcome:?}"
    );

    // The route: list, pick the latest, restore — the note comes back.
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions/{}/rewind", session.0),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 200, "the restore is acknowledged: {body}");
    assert!(
        body["note"]
            .as_str()
            .unwrap_or_default()
            .contains("restored to its prior 12 bytes"),
        "the note names what was restored: {body}"
    );
    assert_eq!(
        std::fs::read_to_string(root.as_path().join("notes.txt")).expect("read back"),
        "the original",
        "the file holds its BEFORE content"
    );

    // The second rewind refuses: the only rewritable operation is
    // already undone (durably, per the tool's own marker).
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions/{}/rewind", session.0),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(
        status, 400,
        "a session with nothing left rewritable refuses: {body}"
    );

    // No tools wired: the honest refusal.
    let (unwired, unwired_state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let unwired_session = unwired_state.create_session().expect("session");
    let (status, body) = post_json(
        &client,
        &format!("{unwired}/v1/sessions/{}/rewind", unwired_session.0),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 400, "no tools wired: the route refuses: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no tool executor"),
        "the refusal says what is missing: {body}"
    );
    let _ = std::fs::remove_dir_all(root.as_path());
}

/// One of every committed event kind the TUI's backend consumes, as one
/// appendable batch (seqs 0..=7): the turn bracket, the user message,
/// the assistant message with usage, the tool call AND its settled
/// result body, a compaction marker, a system note, and the interrupted
/// turn end (the cancellation vocabulary).
fn tui_consumed_event_batch() -> Vec<prax_contract::session::SessionEventData> {
    use prax_contract::llm::TokenUsage;
    use prax_contract::session::{
        AssistantSurface, AttemptId, CompactionId, DerivedSurface, StepId, SurfaceOp,
        TurnEndReason, TurnId,
    };
    use prax_contract::tool::{Provenance, ToolCallId, ToolOutcome};

    vec![
        prax_contract::session::SessionEventData::TurnStart { turn: TurnId(1) },
        prax_contract::session::SessionEventData::UserMessage {
            message: prax_contract::llm::RequestMessage::User {
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: "hi".to_owned(),
                }],
            },
            surface: DerivedSurface {
                op: SurfaceOp::Append,
            },
        },
        prax_contract::session::SessionEventData::AssistantMessage {
            turn: TurnId(1),
            step: StepId(1),
            attempt: AttemptId(1),
            content: vec![prax_contract::llm::ContentBlock::Text {
                text: "hello".to_owned(),
            }],
            usage: Some(TokenUsage {
                input: 10,
                output: 5,
                ..TokenUsage::default()
            }),
            surface: AssistantSurface {
                op: SurfaceOp::Append,
            },
        },
        prax_contract::session::SessionEventData::ToolCall {
            turn: TurnId(1),
            step: StepId(1),
            call: ToolCallId("call-1".to_owned()),
            name: "builtin/run".to_owned(),
            arguments: "{\"command\":\"echo hi\"}".to_owned(),
        },
        prax_contract::session::SessionEventData::ToolResult {
            turn: TurnId(1),
            step: StepId(1),
            call: ToolCallId("call-1".to_owned()),
            outcome: ToolOutcome::Succeeded {
                value: serde_json::json!({}),
                content: vec![prax_contract::llm::ContentBlock::Text {
                    text: "ran".to_owned(),
                }],
                provenance: Provenance {
                    provider: "test".to_owned(),
                    operation: None,
                    policy: None,
                },
            },
            surface: DerivedSurface {
                op: SurfaceOp::Append,
            },
        },
        prax_contract::session::SessionEventData::Compaction {
            compaction: CompactionId(uuid::Uuid::new_v4()),
            // The store refuses a marker whose cutoff is not the seq
            // immediately before it: this batch's marker lands at seq 5,
            // after tool/result (seq 4).
            through_seq: prax_contract::session::SessionSeq(4),
            summary: "the summary".to_owned(),
        },
        prax_contract::session::SessionEventData::SystemMessage {
            message: "a note".to_owned(),
            surface: DerivedSurface {
                op: SurfaceOp::Append,
            },
        },
        prax_contract::session::SessionEventData::TurnEnd {
            turn: TurnId(1),
            reason: TurnEndReason::Interrupted,
        },
    ]
}

/// The SSE surface audit (gw part 1, events): every committed event
/// kind the TUI's backend consumes — user/assistant/system messages,
/// tool call AND result bodies, usage, compaction, the interrupted turn
/// end — rides the replay from seq 0. This pins the carried set against
/// drift; a future event kind the TUI grows must join this test.
#[tokio::test]
async fn sse_replays_every_event_kind_the_tui_consumes() {
    use prax_contract::session::now_millis;

    let (base, state) = spawn_gateway(Arc::new(EchoModel), PolicyMode::AllowBash).await;
    let session = state.create_session().expect("session");
    let handle = state.sessions.open(&session).expect("opens");
    handle
        .append(tui_consumed_event_batch(), now_millis())
        .expect("appends");

    // The replay from seq 0: every line the TUI consumes crosses.
    let mut stream = reqwest::Client::new()
        .get(format!("{base}/v1/sessions/{}/events", session.0))
        .send()
        .await
        .expect("opens SSE")
        .bytes_stream();
    let mut seen = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !seen.contains("turn/end") {
        match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(chunk)) => seen.push_str(&String::from_utf8_lossy(&chunk.expect("chunk"))),
            _ => break,
        }
    }
    let lines: Vec<serde_json::Value> = seen
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();
    let has_tag = |tag: &str| {
        lines
            .iter()
            .any(|line| line["event"] == serde_json::json!(tag))
    };
    for tag in [
        "turn/start",
        "user/message",
        "assistant/message",
        "tool/call",
        "tool/result",
        "compaction",
        "system/message",
        "turn/end",
    ] {
        assert!(has_tag(tag), "the replay carries {tag}: {seen}");
    }
    let assistant = lines
        .iter()
        .find(|line| line["event"] == serde_json::json!("assistant/message"))
        .expect("the assistant line");
    assert_eq!(
        assistant["data"]["usage"]["input"],
        serde_json::json!(10),
        "usage rides the assistant line: {assistant}"
    );
    let result = lines
        .iter()
        .find(|line| line["event"] == serde_json::json!("tool/result"))
        .expect("the tool-result line");
    assert!(
        result["data"]["outcome"].is_object(),
        "the settled outcome body rides the line: {result}"
    );
    assert!(
        seen.contains("ran"),
        "the result's text is in the body: {seen}"
    );
    let end = lines
        .iter()
        .find(|line| line["event"] == serde_json::json!("turn/end"))
        .expect("the turn-end line");
    assert_eq!(
        end["data"]["reason"],
        serde_json::json!("Interrupted"),
        "cancellation settles as the interrupted reason: {end}"
    );
}

/// RED (reopen-bind): `POST /v1/sessions/{id}/agents` binds a NEW
/// agent to an EXISTING durable session — the reopened conversation's
/// door. The body names both ids; status names the session; an unknown
/// session is the session-addressed 404; and a turn submitted through
/// the bound agent appends to THAT session — no second session ever
/// appears in the listing.
#[tokio::test]
async fn bind_agent_route_attaches_to_the_existing_session() {
    let counting = Arc::new(CountingStore::default());
    // The unsizing to the trait object happens at the typed binding.
    let counted = std::sync::Arc::<CountingStore>::clone(&counting);
    let store: Arc<dyn SessionStore> = counted;
    let (base, state) = spawn_gateway_with(
        Arc::new(EchoModel),
        PolicyMode::AllowBash,
        GatewayFixtures {
            store: Some(store),
            ..GatewayFixtures::default()
        },
    )
    .await;
    let client = reqwest::Client::new();

    // An existing durable session.
    let (_, created) = post_json(
        &client,
        &format!("{base}/v1/sessions"),
        serde_json::json!({}),
    )
    .await;
    let session = created["session_id"].as_str().expect("id").to_owned();

    // Bind: 200 with BOTH ids.
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/sessions/{session}/agents"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 200, "the bind answers 200: {body}");
    let agent_id = body["agent_id"].as_str().expect("the agent id").to_owned();
    assert_eq!(
        body["session_id"].as_str(),
        Some(session.as_str()),
        "the bind names the bound session: {body}"
    );

    // The status route resolves the bound session for frontends.
    let status_body = client
        .get(format!("{base}/v1/agents/{agent_id}/status"))
        .send()
        .await
        .expect("gets")
        .json::<serde_json::Value>()
        .await
        .expect("json");
    assert_eq!(
        status_body["session_id"].as_str(),
        Some(session.as_str()),
        "the bound agent drives THAT session: {status_body}"
    );

    // An unknown session is the session-addressed 404.
    let unknown = uuid::Uuid::new_v4().to_string();
    let (status, _) = post_json(
        &client,
        &format!("{base}/v1/sessions/{unknown}/agents"),
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status, 404, "an unknown session is the client's 404");

    // A turn through the bound agent appends to THAT session's log.
    let (status, receipt) = post_json(
        &client,
        &format!("{base}/v1/agents/{agent_id}/messages"),
        serde_json::json!({ "command_id": uuid::Uuid::new_v4().to_string(), "text": "ping" }),
    )
    .await;
    assert_eq!(status, 200, "the turn admits: {receipt}");
    wait_until_idle(&client, &base, &agent_id).await;

    let opened = state
        .sessions
        .open(&prax_contract::session::SessionId(
            uuid::Uuid::parse_str(&session).expect("the session id"),
        ))
        .expect("the bound session opens");
    let turns = opened
        .events(None)
        .into_iter()
        .filter(|event| {
            matches!(
                event.data,
                prax_contract::session::SessionEventData::TurnStart { .. }
            )
        })
        .count();
    assert_eq!(turns, 1, "the bound agent's turn landed in THAT log");

    // No second session was minted: the only `create` on the store is
    // the session the test made — the bind and the turn minted nothing
    // (the in-memory sink lists nothing, so the mint is proven at the
    // source; the real jsonl listing is the E2E's assertion).
    assert_eq!(
        counting.creates.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the bind minted no second session"
    );
}

/// A store that counts its `create` calls: the bind route's
/// "minted nothing" proof reads the counter (the in-memory sink has no
/// durable listing to count instead).
struct CountingStore {
    inner: Arc<dyn SessionStore>,
    creates: std::sync::atomic::AtomicUsize,
}

impl Default for CountingStore {
    fn default() -> Self {
        Self {
            inner: Arc::new(prax_sessions::core::SessionCore::new(Arc::new(
                prax_sessions::core::InMemorySink::new(),
            ))),
            creates: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl SessionStore for CountingStore {
    fn create(
        &self,
        parent: Option<prax_contract::session::SessionId>,
        now: prax_contract::session::Timestamp,
    ) -> Result<prax_contract::session::SessionHandle, prax_contract::session::SessionError> {
        self.creates
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.create(parent, now)
    }

    fn create_with_id(
        &self,
        id: prax_contract::session::SessionId,
        parent: Option<prax_contract::session::SessionId>,
        now: prax_contract::session::Timestamp,
    ) -> Result<prax_contract::session::SessionHandle, prax_contract::session::SessionError> {
        self.inner.create_with_id(id, parent, now)
    }

    fn open(
        &self,
        id: &prax_contract::session::SessionId,
    ) -> Result<prax_contract::session::SessionHandle, prax_contract::session::SessionError> {
        self.inner.open(id)
    }
}

/// The bind route's freebie, pinned: a turn submitted through a BOUND
/// agent gets the same crash self-heal — the stranded predecessor
/// resumes first, then the new ask runs as its own turn, all in the
/// BOUND session (the bind mints no session of its own to heal
/// instead).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_through_a_bound_agent_self_heals_an_open_predecessor() {
    let model = Arc::new(ScriptedTextModel {
        responses: Mutex::new(vec!["fresh answer", "resumed!"]),
    });
    // The state rig, but the session exists FIRST and the agent binds
    // to it (the route under test's shape).
    let sessions: Arc<dyn SessionStore> = Arc::new(SessionCore::new(Arc::new(InMemorySink::new())));
    let agents = Arc::new(AgentRegistryService::new(Arc::clone(&sessions)));
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let executor: Arc<dyn ToolExecutor> =
        Arc::new(ToolExecutorService::new(Arc::clone(&registry), 2));
    let prompt: Arc<dyn SystemPrompt> = Arc::new(SystemPromptService::new("Prax".to_owned()));
    let driver = Arc::new(ReactDriver::new(
        Arc::clone(&sessions),
        registry,
        executor,
        prompt,
        model,
        ModelRoute {
            provider: "test".to_owned(),
            model: "test".to_owned(),
        },
        BackoffPolicy::default(),
    ));
    let state = Arc::new(GatewayState::new(sessions, agents, driver, None));

    let session = state.create_session().expect("the durable session mints");
    // The crash shape: turn 1 opened, never closed.
    state
        .sessions
        .open(&session)
        .expect("opens")
        .append(
            vec![
                prax_contract::session::SessionEventData::TurnStart {
                    turn: prax_contract::session::TurnId(1),
                },
                prax_contract::session::SessionEventData::StepStart {
                    turn: prax_contract::session::TurnId(1),
                    step: prax_contract::session::StepId(1),
                },
            ],
            prax_sessions::core::now_millis(),
        )
        .expect("crash-shaped log");
    // The bind under test.
    let bound = state.create_agent_for(&session).expect("binds");
    assert_eq!(
        bound.session, session,
        "the bound agent drives THAT session"
    );

    let command = prax_contract::auth::CommandId(uuid::Uuid::new_v4().to_string());
    let admitted = state
        .submit_message(&bound.id, command, "the next ask".to_owned())
        .expect("admits");
    assert!(admitted, "first admission spawns the self-healing turn");

    wait_for_turn_ends(&state, &session, 2).await;
    let events = state.sessions.open(&session).expect("opens").events(None);
    let (starts, ends) = count_turn_brackets(&events);
    assert_eq!(
        starts, ends,
        "no nested open brackets — every turn/start closed: {starts} starts vs {ends} ends"
    );
    assert!(
        turn_completed(&events, 1),
        "the stranded turn was resumed to completion through the bound agent"
    );
    assert!(
        turn_completed(&events, 2),
        "the new ask ran as its own turn in the bound session"
    );
}
