//! Integration tests for the MCP stdio client: a configured stdio
//! server's tools register through the contract registry under
//! `mcp/<server>/<tool>` names, calls round-trip through the executor's
//! policy gate (allowed calls reach the server, denied calls never
//! dispatch), and a dead server yields an honest tool failure.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prax_contract::error::Error;
use prax_contract::llm::ContentBlock;
use prax_contract::session::{AgentId, SessionId, StepId, Timestamp, TurnId};
use prax_contract::tool::{
    CancellationToken, PolicyGate, ToolBatch, ToolCall, ToolCallId, ToolOutcome, ToolRegistry,
};
use prax_mcp_manager::{McpManagerService, ServerSpec};
use prax_permission_policy::LivePolicy;
use prax_permission_policy::policy::{Effect, Policy, Rule};
use prax_tools::ToolExecutorService;
use prax_tools::registry::ToolRegistryService;

/// The cargo-built fake stdio MCP server (see `[[bin]]` in
/// Cargo.toml); each test spawns it fresh as its server process.
fn fake_server_path() -> String {
    env!("CARGO_BIN_EXE_fake-mcp-server").to_owned()
}

/// A spec for one fake server under `name`, logging every received
/// request method to `log`.
fn spec(name: &str, args: &[&str], log: &Path) -> ServerSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "PRAX_FAKE_MCP_CALL_LOG".to_owned(),
        log.display().to_string(),
    );
    ServerSpec {
        name: name.to_owned(),
        command: fake_server_path(),
        args: args.iter().map(|argument| (*argument).to_owned()).collect(),
        env,
    }
}

/// A fresh unique log path; the server appends there.
fn log_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "prax-mcp-test-{tag}-{}-{:?}.log",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ))
}

/// A manager configured with one healthy `demo` server (handshake +
/// tools/list already done when `configure` resolves).
async fn demo_manager(tag: &str, args: &[&str]) -> (Arc<McpManagerService>, PathBuf) {
    let log = log_path(tag);
    let manager = Arc::new(McpManagerService::new());
    manager.configure(vec![spec("demo", args, &log)]).await;
    (manager, log)
}

/// Execute one call through the REAL executor over the REAL registry
/// with a policy that allows the `mcp/demo/*` namespace (or nothing,
/// for the deny phase).
fn execute_one(
    executor: &ToolExecutorService,
    registry: &dyn ToolRegistry,
    tool: &str,
    arguments: serde_json::Value,
) -> ToolOutcome {
    let batch = ToolBatch {
        agent: AgentId(uuid::Uuid::new_v4()),
        session: SessionId(uuid::Uuid::new_v4()),
        step: (TurnId(1), StepId(1)),
        snapshot: registry.snapshot(),
        calls: vec![ToolCall {
            call_id: ToolCallId(format!("call-{}", uuid::Uuid::new_v4())),
            // The model addresses the tool by its full display name;
            // the namespace is everything up to the LAST separator
            // (`mcp/<server>`), the name the rest.
            name: match tool.rsplit_once('/') {
                Some((namespace, name)) => prax_contract::tool::NamespacedName {
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                },
                None => prax_contract::tool::NamespacedName {
                    namespace: String::new(),
                    name: tool.to_owned(),
                },
            },
            arguments,
        }],
        cancellation: CancellationToken::new(),
    };
    executor
        .execute(&batch, Timestamp(0))
        .into_iter()
        .next()
        .map(|settled| settled.outcome)
        .expect("one settled call")
}

/// RED (p0a): the manager was an M1 stub — `configure` refused and no
/// server ever spawned. A configured stdio server must come up through
/// the real protocol handshake, expose its tool list, and register
/// both tools through the contract registry under `mcp/<server>/<tool>`
/// names with the server-declared inputSchema verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn a_configured_stdio_server_registers_its_tools() {
    let (manager, log) = demo_manager("register", &[]).await;

    let status = manager.status();
    assert_eq!(
        status.len(),
        1,
        "the configured server is live after configure: {status:?}"
    );
    assert_eq!(
        status[0].tools,
        vec!["echo".to_owned(), "shout".to_owned()],
        "the server's declared tool list, in declaration order: {status:?}"
    );
    assert!(
        manager.warnings().is_empty(),
        "a healthy server warns nothing: {:?}",
        manager.warnings()
    );
    let log_text = std::fs::read_to_string(&log).expect("the server logs its requests");
    assert!(
        log_text.contains("initialize") && log_text.contains("tools/list"),
        "the handshake reached the server: {log_text}"
    );

    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    let registered = manager
        .register_tools(registry.as_ref())
        .expect("registration into a fresh registry");
    assert_eq!(registered, 2, "both server tools register");

    let snapshot = registry.snapshot();
    let names: Vec<String> = snapshot
        .schemas
        .iter()
        .map(|schema| schema.name.to_string())
        .collect();
    assert!(
        names.contains(&"mcp/demo/echo".to_owned()) && names.contains(&"mcp/demo/shout".to_owned()),
        "the tools register under the mcp/<server>/<tool> names: {names:?}"
    );
    let echo = snapshot
        .schemas
        .iter()
        .find(|schema| schema.name.to_string() == "mcp/demo/echo")
        .expect("the echo schema is registered");
    assert_eq!(
        echo.description, "Echo the text argument back verbatim",
        "the server's description travels to the model"
    );
    assert_eq!(
        echo.parameters,
        serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "the text" },
                "extra": { "type": "boolean" },
            },
            "required": ["text"],
        }),
        "the registered schema is the server-declared inputSchema verbatim: {}",
        echo.parameters
    );
}

/// RED (p0a): MCP tools did not exist, so nothing rode the executor's
/// gate. An ALLOWED `mcp/demo/echo` call must round-trip through the
/// real executor gate to the server and settle Succeeded with the
/// echoed text — while the DEFAULT deny (no operator rule for
/// `mcp/*`) must refuse the call as `SecurityDenied` BEFORE dispatch:
/// the server's log proves the call never reached it.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_tool_call_round_trips_through_the_gate() {
    // The allowed call: an operator rule allowlists the server's
    // namespace; the call dispatches and the server answers.
    let (manager, allowed_log) = demo_manager("gate-allow", &[]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration");
    let allow: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        vec![Rule::exact("mcp/demo/*", Effect::Allow)],
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, allow);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    let ToolOutcome::Succeeded { content, .. } = settled else {
        panic!("the allowed mcp tool call must succeed: {settled:?}");
    };
    assert!(
        content.iter().any(|block| matches!(
            block,
            ContentBlock::Text { text } if text == "ping"
        )),
        "the server's echoed answer is the model-visible content: {content:?}"
    );
    let allowed = std::fs::read_to_string(&allowed_log).expect("the allowed server logs");
    assert!(
        allowed.contains("tools/call echo"),
        "the call reached the server: {allowed}"
    );

    // The denied call: the shipped postures carry no mcp/* rule, so the
    // default deny answers — the executor refuses the call BEFORE any
    // dispatch and the server never sees it.
    let (manager, denied_log) = demo_manager("gate-deny", &[]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration");
    let deny: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        Vec::new(),
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, deny);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    assert!(
        matches!(
            settled,
            ToolOutcome::Failed {
                error: Error::SecurityDenied { .. },
                ..
            }
        ),
        "the default deny refuses the call before dispatch: {settled:?}"
    );
    let denied = std::fs::read_to_string(&denied_log).expect("the denied server logs");
    assert!(
        !denied.contains("tools/call"),
        "a policy-denied call never spawns a dispatch — the server saw only the \
         handshake: {denied}"
    );
}

/// RED (p0a): a dead server had no story at all (no servers existed).
/// A server that dies the moment a call arrives must settle the call
/// as an honest FAILED outcome that names the server — never a hang,
/// a panic, or a silent success.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_server_yields_an_honest_tool_failure() {
    let (manager, log) = demo_manager("dead", &["--die-on-call"]).await;
    // Move-and-coerce: a typed binding unsizes without an `as` cast.
    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryService::new());
    manager
        .register_tools(registry.as_ref())
        .expect("registration — the server was alive through the handshake");
    let allow: Arc<dyn PolicyGate> = Arc::new(LivePolicy::new(Policy::from_rules(
        vec![Rule::exact("mcp/demo/*", Effect::Allow)],
        Effect::Deny,
    )));
    let executor = ToolExecutorService::with_gate(Arc::clone(&registry), 4, allow);
    let settled = execute_one(
        &executor,
        registry.as_ref(),
        "mcp/demo/echo",
        serde_json::json!({ "text": "ping" }),
    );
    let ToolOutcome::Failed { content, .. } = settled else {
        panic!("a dead server must fail the call honestly: {settled:?}");
    };
    let text: Vec<&str> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.join("\n");
    assert!(
        text.contains("demo"),
        "the failure names the server: {text}"
    );
    assert!(
        text.contains("connection lost") || text.contains("write to the server failed"),
        "the failure says what happened to the connection: {text}"
    );
    let logged = std::fs::read_to_string(&log).expect("the dying server logs first");
    assert!(
        logged.contains("tools/call echo"),
        "the call DID dispatch (the server died answering it): {logged}"
    );
}
